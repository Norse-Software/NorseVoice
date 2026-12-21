//! Live monitoring (`Direct` and `ProcessedLowLatency`), click-free soft-start ramping,
//! acoustic feedback guard, PipeWire sink/port headphone & Bluetooth inspection, and
//! zero-allocation ringbuffer transfer.

use nv_dsp::db_to_lin;
use nv_ipc::OutputKind;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// Fade-in ramp duration when enabling or unmuting live monitoring (within 20–50 ms).
pub const SOFT_START_MS: f32 = 30.0;

/// Fast fade-out duration when muting or when the feedback guard trips, preventing clicks.
pub const SOFT_STOP_MS: f32 = 10.0;

/// Default monitor output level in dB (research 04 §3.4).
pub const DEFAULT_MONITOR_LEVEL_DB: f32 = -20.0;

/// Minimum allowed monitor level in dB.
pub const MIN_MONITOR_LEVEL_DB: f32 = -60.0;

/// Maximum allowed monitor level in dB.
pub const MAX_MONITOR_LEVEL_DB: f32 = 6.0;

/// Default PipeWire monitor buffer quantum in frames (~5.33 ms at 48 kHz).
pub const DEFAULT_MONITOR_QUANTUM: u32 = 256;

/// "Lower delay" PipeWire monitor buffer quantum in frames (~2.67 ms at 48 kHz),
/// only requested when real-time scheduling (`RT_PROCESS` / `SCHED_FIFO` or `SCHED_RR`)
/// is active.
pub const LOWER_DELAY_QUANTUM: u32 = 128;

/// Preallocated stereo ringbuffer capacity in frames (2 seconds at 48 kHz).
pub const MONITOR_RING_FRAMES: usize = crate::SAMPLE_RATE as usize * 2;

/// Sustained peak envelope threshold (dBFS) that triggers the overload feedback guard.
pub const FEEDBACK_HIGH_LEVEL_DB: f32 = -3.0;

/// Continuous duration (ms) above [`FEEDBACK_HIGH_LEVEL_DB`] before feedback guard trips.
pub const FEEDBACK_HIGH_HOLD_MS: u32 = 500;

/// Minimum RMS (dBFS) required for the narrowband howling detector to consider a tone feedback.
/// Kept well above the `-20 dBFS` test sine default so normal test signals never false-trigger.
pub const FEEDBACK_HOWL_LEVEL_DB: f32 = -12.0;

/// Continuous duration (ms) of narrowband howling above [`FEEDBACK_HOWL_LEVEL_DB`] before tripping.
pub const FEEDBACK_HOWL_HOLD_MS: u32 = 800;

/// Maximum 2nd-order linear prediction residual ratio for a pure tonal howling signal.
pub const FEEDBACK_HOWL_RESIDUAL_MAX: f64 = 0.05;

/// Analysis window in frames for the zero-allocation howling detector (~5.3 ms at 48 kHz).
const HOWL_WINDOW_FRAMES: usize = 256;

/// Release time constant (ms) for the feedback guard's peak envelope tracker so low-frequency
/// oscillations do not reset the hold counter at zero crossings.
const FEEDBACK_PEAK_RELEASE_MS: f32 = 25.0;

/// How live monitoring audio is sourced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MonitorMode {
    /// Raw capture audio routed directly to the monitor output, skipping heavy latency stages such
    /// as noise reduction and lookahead stages.
    #[default]
    Direct,
    /// Routed through the active voice DSP chain (and `process_listen` when a Listen stage is
    /// active) over a low-latency output stream.
    ProcessedLowLatency,
}

/// Detected Bluetooth audio profile for a PipeWire sink.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BluetoothProfile {
    /// High-quality unidirectional playback (A2DP) — high wireless latency (~100–300 ms).
    A2dp,
    /// Bidirectional headset / hands-free profile (HFP/HSP) — latency and echo/quality risk.
    Hfp,
    /// Bluetooth sink whose profile could not be determined from properties.
    Unknown,
}

/// Inspected metadata and safety classification for a PipeWire output sink.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputInfo {
    /// PipeWire sink `node.name`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sink_name: Option<String>,
    /// Human-readable sink description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Detected output kind (`headphones`, `speaker`, or `unknown`).
    pub kind: OutputKind,
    /// Active output port or route name, when reported by PipeWire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_name: Option<String>,
    /// True when the sink routes over Bluetooth (`bluez5` / `device.bus = bluetooth`).
    pub is_bluetooth: bool,
    /// Detected Bluetooth profile when `is_bluetooth` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bluetooth_profile: Option<BluetoothProfile>,
    /// True when PipeWire marks this sink as the current default audio sink.
    #[serde(default)]
    pub is_default: bool,
    /// Estimated baseline output latency in milliseconds when known (for example Bluetooth A2DP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
    /// Clear plain-English warnings for Bluetooth latency/echo or open speaker feedback risk.
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl Default for OutputInfo {
    fn default() -> Self {
        Self {
            sink_name: None,
            description: None,
            kind: OutputKind::Unknown,
            port_name: None,
            is_bluetooth: false,
            bluetooth_profile: None,
            is_default: false,
            latency_ms: None,
            warnings: vec![Self::unknown_output_warning().into()],
        }
    }
}

impl OutputInfo {
    /// Warning emitted when Bluetooth A2DP is active.
    pub const fn bluetooth_a2dp_warning() -> &'static str {
        "Bluetooth output (A2DP) adds ~100-300 ms latency; live monitoring may cause a distracting echo."
    }

    /// Warning emitted when Bluetooth HFP/HSP is active.
    pub const fn bluetooth_hfp_warning() -> &'static str {
        "Bluetooth output (HFP/HSP) adds latency, reduces audio quality, and risks echo while monitoring."
    }

    /// Warning emitted for Bluetooth outputs with an unspecified profile.
    pub const fn bluetooth_unknown_warning() -> &'static str {
        "Bluetooth audio output adds wireless latency and echo risk during live monitoring."
    }

    /// Warning emitted when the output is detected as loudspeakers.
    pub const fn speaker_warning() -> &'static str {
        "Output appears to be speakers, not headphones. Live monitoring on open speakers can cause loud acoustic feedback; confirm you are wearing headphones to enable."
    }

    /// Warning emitted when the output type cannot be confirmed as headphones.
    pub const fn unknown_output_warning() -> &'static str {
        "Output device could not be confirmed as headphones. Confirm you are wearing headphones before enabling monitoring to avoid speaker feedback."
    }

    /// Classifies an audio sink from PipeWire sink, device, and port property maps.
    pub fn from_properties(
        sink_name: Option<&str>,
        sink_props: &BTreeMap<String, String>,
        device_props: &BTreeMap<String, String>,
        port_props: &[BTreeMap<String, String>],
        is_default: bool,
    ) -> Self {
        let prop = |key: &str| sink_props.get(key).or_else(|| device_props.get(key));
        let sink_name_val = sink_name
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| {
                sink_props
                    .get("node.name")
                    .filter(|s| !s.trim().is_empty())
                    .cloned()
            });
        let description = sink_props
            .get("node.description")
            .or_else(|| sink_props.get("node.nick"))
            .or_else(|| device_props.get("device.description"))
            .or_else(|| device_props.get("device.nick"))
            .filter(|s| !s.trim().is_empty())
            .cloned()
            .or_else(|| sink_name_val.clone());

        let port_name = extract_port_name(sink_props, device_props, port_props);

        // Bluetooth detection across sink, device, and node name.
        let api_bluez = prop("device.api").is_some_and(|v| v.eq_ignore_ascii_case("bluez5"));
        let bus_bt = prop("device.bus").is_some_and(|v| v.eq_ignore_ascii_case("bluetooth"));
        let has_bt_keys = prop("api.bluez5.profile").is_some()
            || prop("api.bluez5.codec").is_some()
            || prop("api.bluez5.transport").is_some();
        let name_bt = sink_name_val.as_deref().is_some_and(|n| {
            let lower = n.to_ascii_lowercase();
            lower.starts_with("bluez_output.") || lower.starts_with("bluez_sink.")
        });
        let is_bluetooth = api_bluez || bus_bt || has_bt_keys || name_bt;

        let bluetooth_profile = if is_bluetooth {
            Some(detect_bluetooth_profile(
                sink_name_val.as_deref(),
                sink_props,
                device_props,
            ))
        } else {
            None
        };

        let kind = classify_output_kind(
            sink_name_val.as_deref(),
            port_name.as_deref(),
            sink_props,
            device_props,
            port_props,
            bluetooth_profile,
        );

        let mut warnings = Vec::new();
        if let Some(profile) = bluetooth_profile {
            let msg = match profile {
                BluetoothProfile::A2dp => Self::bluetooth_a2dp_warning(),
                BluetoothProfile::Hfp => Self::bluetooth_hfp_warning(),
                BluetoothProfile::Unknown => Self::bluetooth_unknown_warning(),
            };
            warnings.push(msg.to_owned());
        }
        match kind {
            OutputKind::Headphones => {}
            OutputKind::Speaker => warnings.push(Self::speaker_warning().to_owned()),
            OutputKind::Unknown => warnings.push(Self::unknown_output_warning().to_owned()),
        }

        let latency_ms = match bluetooth_profile {
            Some(BluetoothProfile::A2dp) => Some(180),
            Some(BluetoothProfile::Hfp) => Some(60),
            Some(BluetoothProfile::Unknown) => Some(120),
            None => None,
        };

        Self {
            sink_name: sink_name_val,
            description,
            kind,
            port_name,
            is_bluetooth,
            bluetooth_profile,
            is_default,
            latency_ms,
            warnings,
        }
    }

    /// True when enabling monitoring requires explicit "I am wearing headphones" confirmation.
    pub fn requires_headphone_confirmation(&self) -> bool {
        !matches!(self.kind, OutputKind::Headphones)
    }

    /// Checks whether monitoring may be enabled given `headphones_confirmed`.
    pub fn can_enable_monitoring(&self, headphones_confirmed: bool) -> Result<(), String> {
        if !self.requires_headphone_confirmation() || headphones_confirmed {
            return Ok(());
        }
        Err(match self.kind {
            OutputKind::Speaker => Self::speaker_warning().to_owned(),
            OutputKind::Unknown => Self::unknown_output_warning().to_owned(),
            OutputKind::Headphones => unreachable!(),
        })
    }
}

fn extract_port_name(
    sink_props: &BTreeMap<String, String>,
    device_props: &BTreeMap<String, String>,
    port_props: &[BTreeMap<String, String>],
) -> Option<String> {
    for key in ["port.name", "card.profile.port", "device.profile.port"] {
        if let Some(v) = sink_props
            .get(key)
            .or_else(|| device_props.get(key))
            .filter(|s| !s.trim().is_empty())
        {
            return Some(v.clone());
        }
    }
    for p in port_props {
        if let Some(v) = p
            .get("port.alias")
            .or_else(|| p.get("port.name"))
            .filter(|s| !s.trim().is_empty())
        {
            return Some(v.clone());
        }
    }
    None
}

fn detect_bluetooth_profile(
    sink_name: Option<&str>,
    sink_props: &BTreeMap<String, String>,
    device_props: &BTreeMap<String, String>,
) -> BluetoothProfile {
    let candidates = [
        sink_props.get("api.bluez5.profile").map(String::as_str),
        device_props.get("api.bluez5.profile").map(String::as_str),
        sink_props.get("device.profile.name").map(String::as_str),
        device_props.get("device.profile.name").map(String::as_str),
        sink_props
            .get("device.profile.description")
            .map(String::as_str),
        device_props
            .get("device.profile.description")
            .map(String::as_str),
        sink_props.get("api.bluez5.codec").map(String::as_str),
        device_props.get("api.bluez5.codec").map(String::as_str),
        sink_name,
    ];
    for text in candidates.into_iter().flatten() {
        let lower = text.to_ascii_lowercase();
        if lower.contains("headset")
            || lower.contains("handsfree")
            || lower.contains("hfp")
            || lower.contains("hsp")
            || lower.contains("cvsd")
            || lower.contains("msbc")
        {
            return BluetoothProfile::Hfp;
        }
        if lower.contains("a2dp")
            || lower.contains("ldac")
            || lower.contains("aptx")
            || lower == "sbc"
            || lower.contains("sbc_xq")
            || lower.contains("aac")
        {
            return BluetoothProfile::A2dp;
        }
    }
    BluetoothProfile::Unknown
}

fn classify_text_hint(text: &str) -> Option<OutputKind> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("headphone")
        || lower.contains("headset")
        || lower.contains("earphone")
        || lower.contains("earbud")
        || lower.contains("hands-free")
        || lower.contains("handsfree")
    {
        return Some(OutputKind::Headphones);
    }
    if lower.contains("speaker")
        || lower.contains("lineout")
        || lower.contains("line-out")
        || lower.contains("hdmi")
        || lower.contains("displayport")
        || lower.contains("soundbar")
    {
        return Some(OutputKind::Speaker);
    }
    None
}

fn classify_form_factor(value: &str) -> Option<OutputKind> {
    match value.trim().to_ascii_lowercase().as_str() {
        "headphone" | "headphones" | "headset" | "earphone" | "earbuds" | "hands-free" => {
            Some(OutputKind::Headphones)
        }
        "speaker" | "internal" | "hifi" | "tv" | "monitor" | "car" | "portable" => {
            Some(OutputKind::Speaker)
        }
        _ => None,
    }
}

fn classify_output_kind(
    sink_name: Option<&str>,
    port_name: Option<&str>,
    sink_props: &BTreeMap<String, String>,
    device_props: &BTreeMap<String, String>,
    port_props: &[BTreeMap<String, String>],
    bt_profile: Option<BluetoothProfile>,
) -> OutputKind {
    // 1. Active port properties & name (highest specificity for combo jacks / ALSA UCM).
    for p in port_props {
        if let Some(kind) = p
            .get("device.form-factor")
            .and_then(|v| classify_form_factor(v))
        {
            return kind;
        }
        for key in ["port.alias", "port.name", "device.icon-name"] {
            if let Some(kind) = p.get(key).and_then(|v| classify_text_hint(v)) {
                return kind;
            }
        }
    }
    if let Some(kind) = port_name.and_then(classify_text_hint) {
        return kind;
    }

    // 2. Explicit `device.form-factor` on sink or device.
    for map in [sink_props, device_props] {
        if let Some(kind) = map
            .get("device.form-factor")
            .and_then(|v| classify_form_factor(v))
        {
            return kind;
        }
    }

    // 3. `device.icon-name` on sink or device.
    for map in [sink_props, device_props] {
        if let Some(kind) = map
            .get("device.icon-name")
            .and_then(|v| classify_text_hint(v))
        {
            return kind;
        }
    }

    // 4. Profile, description, nick, or node name hints.
    for map in [sink_props, device_props] {
        for key in [
            "device.profile.name",
            "device.profile.description",
            "node.description",
            "node.nick",
            "device.description",
            "device.nick",
        ] {
            if let Some(kind) = map.get(key).and_then(|v| classify_text_hint(v)) {
                return kind;
            }
        }
    }
    if let Some(kind) = sink_name.and_then(classify_text_hint) {
        return kind;
    }

    // 5. HFP/HSP Bluetooth profiles are headset profiles.
    if matches!(bt_profile, Some(BluetoothProfile::Hfp)) {
        return OutputKind::Headphones;
    }

    OutputKind::Unknown
}

/// Click-free soft-start fade-in (30 ms) and fast fade-out (10 ms) gain envelope for monitoring.
/// Zero heap allocations.
#[derive(Clone, Debug)]
pub struct SoftStartRamp {
    gain: f32,
    target: f32,
    up_step: f32,
    down_step: f32,
    user_gain: f32,
}

impl SoftStartRamp {
    /// Creates a ramp starting muted (`gain = 0.0`) at `sample_rate` Hz.
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(1) as f32;
        let up_frames = (SOFT_START_MS * 0.001 * sr).max(1.0);
        let down_frames = (SOFT_STOP_MS * 0.001 * sr).max(1.0);
        Self {
            gain: 0.0,
            target: 0.0,
            up_step: 1.0 / up_frames,
            down_step: 1.0 / down_frames,
            user_gain: db_to_lin(DEFAULT_MONITOR_LEVEL_DB),
        }
    }

    /// Sets the target monitor level in dB (clamped to `[MIN_MONITOR_LEVEL_DB, MAX_MONITOR_LEVEL_DB]`).
    pub fn set_level_db(&mut self, level_db: f32) {
        let clamped = if level_db.is_finite() {
            level_db.clamp(MIN_MONITOR_LEVEL_DB, MAX_MONITOR_LEVEL_DB)
        } else {
            DEFAULT_MONITOR_LEVEL_DB
        };
        self.user_gain = db_to_lin(clamped);
    }

    /// Starts or resumes the soft fade-in ramp toward `1.0`.
    pub fn enable(&mut self) {
        self.target = 1.0;
    }

    /// Starts a smooth fade-out toward `0.0`.
    pub fn disable(&mut self) {
        self.target = 0.0;
    }

    /// Ducks immediately toward `0.0` (uses the fast fade-out ramp to avoid a click).
    pub fn duck(&mut self) {
        self.target = 0.0;
    }

    /// Resets the envelope to `0.0` immediately.
    pub fn reset(&mut self) {
        self.gain = 0.0;
        self.target = 0.0;
    }

    /// True while either targeting audible output or still ramping down to zero.
    pub fn is_active(&self) -> bool {
        self.target > 0.0 || self.gain > 0.0
    }

    /// Current linear ramp factor in `[0.0, 1.0]`.
    pub fn current_ramp(&self) -> f32 {
        self.gain
    }

    /// Target user linear gain.
    pub fn user_gain(&self) -> f32 {
        self.user_gain
    }

    /// Advances the ramp by one stereo frame and returns the attenuated `(left, right)` pair.
    #[inline]
    pub fn apply_stereo_frame(&mut self, left: f32, right: f32) -> (f32, f32) {
        if self.gain < self.target {
            self.gain = (self.gain + self.up_step).min(self.target);
        } else if self.gain > self.target {
            self.gain = (self.gain - self.down_step).max(self.target);
        }
        let g = self.gain * self.user_gain;
        (left * g, right * g)
    }
}

/// Zero-allocation acoustic feedback and howling guard.
///
/// Detects:
/// 1. Sustained overload / clipping loop (`>= -3.0 dBFS` peak envelope continuously for `>= 500 ms`).
/// 2. Sustained narrowband tonal howling (`>= -12.0 dBFS` RMS with 2nd-order linear prediction
///    residual `< 0.05` continuously for `>= 800 ms`).
#[derive(Clone, Debug)]
pub struct FeedbackGuard {
    high_threshold_lin: f32,
    high_hold_frames: u64,
    high_frames: u64,
    peak_env: f32,
    peak_decay: f32,

    howl_rms_threshold_lin: f64,
    howl_hold_frames: u64,
    howl_frames: u64,
    win_frames: usize,
    e0: f64,
    e1: f64,
    e2: f64,
    x1: f64,
    x2: f64,

    tripped_reason: Option<&'static str>,
}

impl FeedbackGuard {
    /// Creates a guard tuned for `sample_rate` Hz.
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(1);
        let release_samples = FEEDBACK_PEAK_RELEASE_MS * 0.001 * sr as f32;
        let peak_decay = if release_samples > 1.0 {
            (-1.0 / release_samples).exp()
        } else {
            0.0
        };
        Self {
            high_threshold_lin: db_to_lin(FEEDBACK_HIGH_LEVEL_DB),
            high_hold_frames: u64::from(sr) * u64::from(FEEDBACK_HIGH_HOLD_MS) / 1000,
            high_frames: 0,
            peak_env: 0.0,
            peak_decay,

            howl_rms_threshold_lin: f64::from(db_to_lin(FEEDBACK_HOWL_LEVEL_DB)),
            howl_hold_frames: u64::from(sr) * u64::from(FEEDBACK_HOWL_HOLD_MS) / 1000,
            howl_frames: 0,
            win_frames: 0,
            e0: 0.0,
            e1: 0.0,
            e2: 0.0,
            x1: 0.0,
            x2: 0.0,

            tripped_reason: None,
        }
    }

    /// Clears a tripped state and resets all detectors.
    pub fn reset(&mut self) {
        self.high_frames = 0;
        self.peak_env = 0.0;
        self.howl_frames = 0;
        self.win_frames = 0;
        self.e0 = 0.0;
        self.e1 = 0.0;
        self.e2 = 0.0;
        self.x1 = 0.0;
        self.x2 = 0.0;
        self.tripped_reason = None;
    }

    /// True once feedback has been detected until [`Self::reset`] is called.
    pub fn is_tripped(&self) -> bool {
        self.tripped_reason.is_some()
    }

    /// Plain-English explanation if the guard tripped.
    pub fn reason(&self) -> Option<&'static str> {
        self.tripped_reason
    }

    /// Observes one stereo monitor frame before soft-start attenuation.
    /// Returns `Some(reason)` on the exact transition where feedback is detected.
    #[inline]
    pub fn observe_stereo(&mut self, left: f32, right: f32) -> Option<&'static str> {
        if self.tripped_reason.is_some() {
            return None;
        }
        let l = if left.is_finite() { left.abs() } else { 0.0 };
        let r = if right.is_finite() { right.abs() } else { 0.0 };
        let peak = l.max(r);
        self.peak_env = if peak >= self.peak_env {
            peak
        } else {
            self.peak_env * self.peak_decay
        };

        if self.peak_env >= self.high_threshold_lin {
            self.high_frames += 1;
            if self.high_frames >= self.high_hold_frames {
                let reason = "Listening stopped: it sounded like feedback (sustained high level)";
                self.tripped_reason = Some(reason);
                return Some(reason);
            }
        } else {
            self.high_frames = 0;
        }

        // Narrowband howling detector over mono sum using 2nd-order linear prediction residual.
        let mono = 0.5
            * (f64::from(if left.is_finite() { left } else { 0.0 })
                + f64::from(if right.is_finite() { right } else { 0.0 }));
        self.e0 += mono * mono;
        self.e1 += mono * self.x1;
        self.e2 += mono * self.x2;
        self.x2 = self.x1;
        self.x1 = mono;
        self.win_frames += 1;

        if self.win_frames >= HOWL_WINDOW_FRAMES {
            let n = self.win_frames as f64;
            let rms = (self.e0 / n).sqrt();
            let tonal = if rms >= self.howl_rms_threshold_lin && self.e0 > 1e-12 {
                let a = (2.0 * self.e1 / self.e0).clamp(-2.0, 2.0);
                let residual =
                    ((2.0 + a * a) * self.e0 - 4.0 * a * self.e1 + 2.0 * self.e2) / self.e0;
                residual.max(0.0) < FEEDBACK_HOWL_RESIDUAL_MAX
            } else {
                false
            };

            if tonal {
                self.howl_frames += self.win_frames as u64;
                if self.howl_frames >= self.howl_hold_frames {
                    let reason =
                        "Listening stopped: it sounded like feedback (sustained howling tone)";
                    self.tripped_reason = Some(reason);
                    return Some(reason);
                }
            } else {
                self.howl_frames = 0;
            }

            self.win_frames = 0;
            self.e0 = 0.0;
            self.e1 = 0.0;
            self.e2 = 0.0;
        }

        None
    }
}

/// Component-wise live monitoring latency breakdown in samples and milliseconds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LatencyBreakdown {
    /// Requested buffer quantum in frames (`256` default, or `128` for "Lower delay").
    pub requested_quantum: u32,
    /// Actual buffer quantum in frames observed from the audio backend, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_quantum: Option<u32>,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Graph / output stream latency in milliseconds.
    pub output_ms: f32,
    /// Monitor DSP chain latency in milliseconds (`0.0` for `Direct` and `ProcessedLowLatency`).
    pub dsp_ms: f32,
    /// Extra wireless/Bluetooth output latency in milliseconds, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bluetooth_ms: Option<f32>,
    /// Total estimated monitoring latency in milliseconds.
    pub total_ms: f32,
}

/// Plain-English explanation when the PipeWire graph runs at a higher quantum than requested.
pub fn quantum_warning(requested: u32, actual: u32, sample_rate: u32) -> Option<String> {
    if actual > requested && sample_rate > 0 {
        let ms = (actual as f32 * 1000.0 / sample_rate as f32).round() as u32;
        Some(format!(
            "Your audio system runs at {actual} samples ({ms} ms) right now. Another program asks for more delay."
        ))
    } else {
        None
    }
}

/// Plain-English explanation when "Lower delay" (`128`) falls back to `256` because real-time
/// priority is unavailable.
pub const fn lower_delay_fallback_warning() -> &'static str {
    "Lower delay (128 samples) requires real-time priority; using 256 samples instead (audio may crackle under load without real-time priority)."
}

/// Plain-English real-time priority status line when real-time scheduling is not active.
pub const fn no_realtime_warning() -> &'static str {
    "Real-time priority: no (audio may crackle under load)"
}

/// Desired live monitoring configuration for one open capture device.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MonitorConfig {
    /// Whether live monitoring is requested.
    pub enabled: bool,
    /// `Direct` (raw, skips heavy latency stages) or `ProcessedLowLatency` (active voice chain).
    #[serde(default)]
    pub mode: MonitorMode,
    /// Monitor output gain in dB (`-60.0..=6.0`, default `-20.0`).
    pub level_db: f32,
    /// User confirmed wearing headphones when output is speakers or unknown.
    #[serde(default)]
    pub headphones_confirmed: bool,
    /// Optional PipeWire sink `node.name` (`None` uses the default output sink).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sink: Option<String>,
    /// Request "Lower delay" (`128` frames quantum instead of `256`); only honored with RT priority.
    #[serde(default)]
    pub lower_delay: bool,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: MonitorMode::Direct,
            level_db: DEFAULT_MONITOR_LEVEL_DB,
            headphones_confirmed: false,
            sink: None,
            lower_delay: false,
        }
    }
}

/// Real-time control messages sent from the engine control loop to the session pump over `rtrb`.
pub enum MonitorControl {
    /// Enables or updates live monitoring with a freshly created ringbuffer producer.
    Enable {
        mode: MonitorMode,
        level_db: f32,
        ring_tx: rtrb::Producer<f32>,
    },
    /// Updates mode and level without replacing the active ringbuffer.
    Update { mode: MonitorMode, level_db: f32 },
    /// Disables monitoring (triggers soft fade-out and drops the ringbuffer producer).
    Disable,
    /// Clears a tripped feedback guard so monitoring can be re-enabled.
    ResetFeedback,
    /// Streams pre-roll stereo `f32` audio from `ring_rx` into the active monitor output, mixed
    /// click-free on the audio thread without allocating.
    StartPreroll {
        ring_rx: rtrb::Consumer<f32>,
        gain: f32,
    },
    /// Stops any active pre-roll stream on the audio thread.
    StopPreroll,
}

/// Audio-thread live monitoring processor bridging capture/DSP to an `rtrb` ringbuffer.
///
/// Performs **zero heap allocations, zero locks, and zero I/O** inside [`Self::process`].
pub struct MonitorBridge {
    channels: usize,
    mode: MonitorMode,
    enabled: bool,
    sink_disconnected: bool,
    ramp: SoftStartRamp,
    guard: FeedbackGuard,
    ring_tx: Option<rtrb::Producer<f32>>,
    preroll_rx: Option<rtrb::Consumer<f32>>,
    preroll_gain: f32,
    preroll_active: bool,
    dropped_frames: u64,
}

impl MonitorBridge {
    /// Preallocates the monitor bridge for `sample_rate` Hz and `input_channels` channels.
    pub fn new(sample_rate: u32, input_channels: u16) -> Self {
        Self {
            channels: usize::from(input_channels.max(1)),
            mode: MonitorMode::Direct,
            enabled: false,
            sink_disconnected: false,
            ramp: SoftStartRamp::new(sample_rate),
            guard: FeedbackGuard::new(sample_rate),
            ring_tx: None,
            preroll_rx: None,
            preroll_gain: 1.0,
            preroll_active: false,
            dropped_frames: 0,
        }
    }

    /// Current monitor routing mode.
    pub fn mode(&self) -> MonitorMode {
        self.mode
    }

    /// True while monitoring is logically enabled (not disabled and not tripped by feedback).
    pub fn is_enabled(&self) -> bool {
        self.enabled && !self.guard.is_tripped()
    }

    /// True once the feedback guard has tripped until reset.
    pub fn is_feedback_tripped(&self) -> bool {
        self.guard.is_tripped()
    }

    /// True while a pre-roll stream is actively mixing into the monitor output.
    pub fn is_preroll_active(&self) -> bool {
        self.preroll_active
    }

    /// Number of stereo frames dropped because the output ringbuffer was full.
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    /// Returns `true` once if the output sink abandoned the ringbuffer while monitoring was enabled.
    pub fn take_sink_disconnected(&mut self) -> bool {
        std::mem::take(&mut self.sink_disconnected)
    }

    /// Access to the soft-start ramp state (for diagnostics and tests).
    pub fn ramp(&self) -> &SoftStartRamp {
        &self.ramp
    }

    /// Applies a [`MonitorControl`] command on the audio thread without allocating.
    /// Note: dropping an old `Producer` happens here when switching rings; normal audio ticks
    /// never allocate or free.
    pub fn apply_control(&mut self, ctrl: MonitorControl) {
        match ctrl {
            MonitorControl::Enable {
                mode,
                level_db,
                ring_tx,
            } => {
                self.mode = mode;
                self.ramp.set_level_db(level_db);
                self.guard.reset();
                self.ring_tx = Some(ring_tx);
                self.enabled = true;
                self.sink_disconnected = false;
                self.ramp.reset();
                self.ramp.enable();
            }
            MonitorControl::Update { mode, level_db } => {
                self.mode = mode;
                self.ramp.set_level_db(level_db);
                if self.enabled && !self.guard.is_tripped() {
                    self.ramp.enable();
                }
            }
            MonitorControl::Disable => {
                self.enabled = false;
                self.sink_disconnected = false;
                self.preroll_active = false;
                self.preroll_rx = None;
                self.ramp.disable();
            }
            MonitorControl::ResetFeedback => {
                self.guard.reset();
                self.sink_disconnected = false;
                if self.enabled {
                    self.ramp.enable();
                }
            }
            MonitorControl::StartPreroll { ring_rx, gain } => {
                self.preroll_rx = Some(ring_rx);
                self.preroll_gain = if gain.is_finite() {
                    gain.clamp(0.0, 2.0)
                } else {
                    1.0
                };
                self.preroll_active = true;
            }
            MonitorControl::StopPreroll => {
                self.preroll_active = false;
                self.preroll_rx = None;
            }
        }
    }

    /// Direct ring attachment helper for synchronous unit tests (avoids `rtrb` control channel).
    pub fn attach_for_test(
        &mut self,
        mode: MonitorMode,
        level_db: f32,
        ring_tx: rtrb::Producer<f32>,
    ) {
        self.apply_control(MonitorControl::Enable {
            mode,
            level_db,
            ring_tx,
        });
    }

    /// Disables monitoring with click-free fade-out.
    pub fn disable(&mut self) {
        self.enabled = false;
        self.preroll_active = false;
        self.ramp.disable();
    }

    #[inline]
    fn next_preroll_frame(&mut self) -> (f32, f32) {
        if !self.preroll_active {
            return (0.0, 0.0);
        }
        let Some(rx) = self.preroll_rx.as_mut() else {
            self.preroll_active = false;
            return (0.0, 0.0);
        };
        if rx.slots() >= 2
            && let Ok(chunk) = rx.read_chunk(2)
        {
            let (a, b) = chunk.as_slices();
            let (l, r) = match (a.len(), b.len()) {
                (2, _) => (a[0], a[1]),
                (1, 1) => (a[0], b[0]),
                _ => (0.0, 0.0),
            };
            chunk.commit_all();
            return (l, r);
        }
        if rx.is_abandoned() {
            self.preroll_active = false;
        }
        (0.0, 0.0)
    }

    /// Processes one block of interleaved capture audio (`raw`) and processed/listen audio
    /// (`processed`) and pushes stereo `f32` monitor samples into the preallocated `rtrb` ring.
    ///
    /// Performs **zero heap allocations, zero locks, and zero I/O**.
    /// Returns `Some(reason)` if the feedback guard tripped during this block.
    pub fn process(&mut self, raw: &[f32], processed: &[f32]) -> Option<&'static str> {
        if !self.enabled && !self.ramp.is_active() {
            return None;
        }
        if self
            .ring_tx
            .as_ref()
            .is_some_and(rtrb::Producer::is_abandoned)
        {
            self.ring_tx = None;
            self.preroll_active = false;
            self.preroll_rx = None;
            self.ramp.reset();
            if self.enabled {
                self.enabled = false;
                self.sink_disconnected = true;
            }
            return None;
        }
        let n_ch = self.channels;
        if n_ch == 0 {
            return None;
        }
        let src = match self.mode {
            MonitorMode::Direct => raw,
            MonitorMode::ProcessedLowLatency => processed,
        };
        let frames = src.len() / n_ch;
        if frames == 0 {
            return None;
        }
        let mut tripped = None;
        let user_boost = self.ramp.user_gain().max(1.0);

        // Compute writable slots first without holding a mutable borrow on `self.ring_tx` across
        // `self.next_preroll_frame()`.
        let slots = self.ring_tx.as_ref()?.slots();
        let writable_frames = (slots / 2).min(frames);
        if writable_frames < frames {
            self.dropped_frames += (frames - writable_frames) as u64;
        }

        // Write available stereo frames directly into the ring slices (zero temporary Vec).
        let mut frame_idx = 0;
        if writable_frames > 0 {
            // Pull pre-roll frames first per sample, then write into ring chunk.
            // Wait: we can't hold `ring.write_chunk` across `&mut self`, so split borrows on fields!
            let ramp = &mut self.ramp;
            let guard = &mut self.guard;
            let preroll_rx = &mut self.preroll_rx;
            let preroll_active = &mut self.preroll_active;
            let preroll_gain = self.preroll_gain;
            let ring = self.ring_tx.as_mut()?;

            if let Ok(mut chunk) = ring.write_chunk(writable_frames * 2) {
                let (first, second) = chunk.as_mut_slices();
                // First slice may have an odd length if ring wrap occurred mid-sample; process via a
                // unified cursor over `(first, second)` without allocating.
                let mut pos = 0usize;
                while frame_idx < writable_frames {
                    let base = frame_idx * n_ch;
                    let (in_l, in_r) = match n_ch {
                        1 => (src[base], src[base]),
                        _ => (src[base], src[base + 1]),
                    };
                    if self.enabled
                        && !guard.is_tripped()
                        && let Some(reason) =
                            guard.observe_stereo(in_l * user_boost, in_r * user_boost)
                    {
                        self.enabled = false;
                        *preroll_active = false;
                        ramp.duck();
                        tripped = Some(reason);
                    }
                    let (mut out_l, mut out_r) = ramp.apply_stereo_frame(in_l, in_r);
                    if *preroll_active {
                        let (pr_l, pr_r) = pull_preroll_pair(preroll_rx, preroll_active);
                        let g = preroll_gain * ramp.user_gain();
                        out_l = (out_l + pr_l * g).clamp(-1.0, 1.0);
                        out_r = (out_r + pr_r * g).clamp(-1.0, 1.0);
                    }
                    write_ring_sample(first, second, pos, out_l);
                    write_ring_sample(first, second, pos + 1, out_r);
                    pos += 2;
                    frame_idx += 1;
                }
                chunk.commit_all();
            }
        }

        // Continue advancing feedback guard, pre-roll, and ramp even for dropped frames so
        // detection stays sample-accurate.
        while frame_idx < frames {
            let base = frame_idx * n_ch;
            let (in_l, in_r) = match n_ch {
                1 => (src[base], src[base]),
                _ => (src[base], src[base + 1]),
            };
            if self.enabled
                && !self.guard.is_tripped()
                && let Some(reason) = self
                    .guard
                    .observe_stereo(in_l * user_boost, in_r * user_boost)
            {
                self.enabled = false;
                self.preroll_active = false;
                self.ramp.duck();
                tripped = Some(reason);
            }
            let _ = self.ramp.apply_stereo_frame(in_l, in_r);
            let _ = self.next_preroll_frame();
            frame_idx += 1;
        }

        tripped
    }
}

#[inline]
fn pull_preroll_pair(
    preroll_rx: &mut Option<rtrb::Consumer<f32>>,
    preroll_active: &mut bool,
) -> (f32, f32) {
    if !*preroll_active {
        return (0.0, 0.0);
    }
    let Some(rx) = preroll_rx.as_mut() else {
        *preroll_active = false;
        return (0.0, 0.0);
    };
    if rx.slots() >= 2
        && let Ok(chunk) = rx.read_chunk(2)
    {
        let (a, b) = chunk.as_slices();
        let (l, r) = match (a.len(), b.len()) {
            (2, _) => (a[0], a[1]),
            (1, 1) => (a[0], b[0]),
            _ => (0.0, 0.0),
        };
        chunk.commit_all();
        return (l, r);
    }
    if rx.is_abandoned() {
        *preroll_active = false;
    }
    (0.0, 0.0)
}

#[inline]
fn write_ring_sample(first: &mut [f32], second: &mut [f32], idx: usize, val: f32) {
    if idx < first.len() {
        first[idx] = val;
    } else {
        second[idx - first.len()] = val;
    }
}

/// Real-time-safe consumer pull helper used by both PipeWire output callbacks and
/// [`crate::fake::FakeMonitorSink`]. Never allocates or locks.
///
/// Fills `out` completely: reads up to `out.len()` samples from `consumer`, pads any shortfall
/// with `0.0` (silence), and increments `underruns` when a shortfall occurs. Returns the number
/// of real samples read from the ring.
#[inline]
pub fn pull_from_ring(
    consumer: &mut rtrb::Consumer<f32>,
    out: &mut [f32],
    underruns: &AtomicU64,
) -> usize {
    let available = consumer.slots().min(out.len());
    if available > 0
        && let Ok(chunk) = consumer.read_chunk(available)
    {
        let (a, b) = chunk.as_slices();
        let a_len = a.len();
        out[..a_len].copy_from_slice(a);
        if !b.is_empty() {
            out[a_len..a_len + b.len()].copy_from_slice(b);
        }
        chunk.commit_all();
    }
    if available < out.len() {
        out[available..].fill(0.0);
        underruns.fetch_add(1, Ordering::Relaxed);
    }
    available
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn props(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn classifies_headphones_speakers_and_bluetooth_profiles() {
        // Wired headphones via port + form-factor.
        let hp = OutputInfo::from_properties(
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo"),
            &props(&[
                ("node.description", "Built-in Audio Analog Stereo"),
                ("device.form-factor", "headphone"),
            ]),
            &BTreeMap::new(),
            &[props(&[("port.name", "analog-output-headphones")])],
            true,
        );
        assert_eq!(hp.kind, OutputKind::Headphones);
        assert!(!hp.is_bluetooth);
        assert!(hp.warnings.is_empty());
        assert!(!hp.requires_headphone_confirmation());
        assert!(hp.can_enable_monitoring(false).is_ok());

        // Laptop / desktop speakers require explicit headphone confirmation.
        let spk = OutputInfo::from_properties(
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo"),
            &props(&[
                ("node.description", "Built-in Audio Speaker"),
                ("device.form-factor", "internal"),
            ]),
            &BTreeMap::new(),
            &[props(&[("port.name", "analog-output-speaker")])],
            true,
        );
        assert_eq!(spk.kind, OutputKind::Speaker);
        assert!(!spk.is_bluetooth);
        assert!(spk.requires_headphone_confirmation());
        assert!(spk.can_enable_monitoring(false).is_err());
        assert!(spk.can_enable_monitoring(true).is_ok());
        assert!(spk.warnings.iter().any(|w| w.contains("speakers")));

        // Bluetooth A2DP headphones: Headphones kind, but explicit A2DP latency/echo warning.
        let bt_a2dp = OutputInfo::from_properties(
            Some("bluez_output.test_bt_1.a2dp-sink"),
            &props(&[
                ("node.description", "WH-1000XM5"),
                ("device.api", "bluez5"),
                ("device.bus", "bluetooth"),
                ("api.bluez5.profile", "a2dp-sink"),
                ("device.form-factor", "headphone"),
            ]),
            &BTreeMap::new(),
            &[],
            true,
        );
        assert_eq!(bt_a2dp.kind, OutputKind::Headphones);
        assert!(bt_a2dp.is_bluetooth);
        assert_eq!(bt_a2dp.bluetooth_profile, Some(BluetoothProfile::A2dp));
        assert!(bt_a2dp.warnings.iter().any(|w| w.contains("A2DP")));

        // Bluetooth HFP headset: HFP profile warning.
        let bt_hfp = OutputInfo::from_properties(
            Some("bluez_output.test_bt_2.handsfree-headset"),
            &props(&[
                ("node.description", "BT Headset"),
                ("device.api", "bluez5"),
                ("api.bluez5.profile", "headset-head-unit-msbc"),
            ]),
            &BTreeMap::new(),
            &[],
            false,
        );
        assert_eq!(bt_hfp.kind, OutputKind::Headphones);
        assert!(bt_hfp.is_bluetooth);
        assert_eq!(bt_hfp.bluetooth_profile, Some(BluetoothProfile::Hfp));
        assert!(bt_hfp.warnings.iter().any(|w| w.contains("HFP/HSP")));

        // Unknown output also requires headphone confirmation.
        let unknown = OutputInfo::from_properties(
            Some("virtual-sink"),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &[],
            false,
        );
        assert_eq!(unknown.kind, OutputKind::Unknown);
        assert!(unknown.requires_headphone_confirmation());
        assert!(unknown.can_enable_monitoring(false).is_err());
    }

    #[test]
    fn soft_start_ramps_smoothly_over_30ms_without_click() {
        let mut ramp = SoftStartRamp::new(48_000);
        ramp.set_level_db(0.0);
        ramp.enable();

        let frames = (SOFT_START_MS * 0.001 * 48_000.0).round() as usize;
        assert!(
            (960..=2400).contains(&frames),
            "20..50 ms at 48 kHz: {frames}"
        );

        let mut prev = 0.0f32;
        let mut max_step = 0.0f32;
        for i in 0..frames {
            let (out, _) = ramp.apply_stereo_frame(1.0, 1.0);
            if i == 0 {
                assert!(out < 0.002, "first sample must start near zero, got {out}");
            }
            max_step = max_step.max((out - prev).abs());
            assert!(out >= prev, "ramp must increase monotonically");
            prev = out;
        }
        assert!((prev - 1.0).abs() < 1e-3, "reached full target: {prev}");
        assert!(max_step < 0.002, "step must be click-free: {max_step}");
    }

    #[test]
    fn feedback_guard_trips_on_high_level_and_howling_but_ignores_normal_speech_and_minus20_sine() {
        // 1. Default -20 dBFS 1 kHz sine (like FakeBackend::default) for 2 seconds never trips.
        let mut guard = FeedbackGuard::new(48_000);
        let amp_m20 = db_to_lin(-20.0);
        for n in 0..(48_000 * 2) {
            let x = amp_m20 * (TAU * 1000.0 * n as f64 / 48_000.0).sin() as f32;
            assert!(guard.observe_stereo(x, x).is_none());
        }
        assert!(!guard.is_tripped());

        // 2. Short -1 dBFS burst (< 500 ms) does not trip.
        for n in 0..10_000 {
            let x = 0.9 * (TAU * 440.0 * n as f64 / 48_000.0).sin() as f32;
            assert!(guard.observe_stereo(x, x).is_none());
        }
        // Silence resets the hold timer.
        for _ in 0..4800 {
            assert!(guard.observe_stereo(0.0, 0.0).is_none());
        }

        // 3. Sustained -1 dBFS feedback loop (>= 500 ms) trips.
        let mut tripped_msg = None;
        for n in 0..48_000 {
            let x = 0.9 * (TAU * 1200.0 * n as f64 / 48_000.0).sin() as f32;
            if let Some(msg) = guard.observe_stereo(x, x) {
                tripped_msg = Some(msg);
                break;
            }
        }
        assert!(
            tripped_msg.is_some_and(|m| m.contains("feedback")),
            "{tripped_msg:?}"
        );
        assert!(guard.is_tripped());

        // 4. Narrowband howling tone at -8 dBFS (below -3 dBFS!) trips after ~800 ms.
        guard.reset();
        let amp_m8 = db_to_lin(-8.0);
        let mut howl_msg = None;
        for n in 0..48_000 * 2 {
            let x = amp_m8 * (TAU * 2400.0 * n as f64 / 48_000.0).sin() as f32;
            if let Some(msg) = guard.observe_stereo(x, x) {
                howl_msg = Some(msg);
                break;
            }
        }
        assert!(
            howl_msg.is_some_and(|m| m.contains("howling")),
            "{howl_msg:?}"
        );
    }

    #[test]
    fn monitor_bridge_routes_direct_vs_processed_low_latency_and_listen_stage() {
        use crate::backend::MonitorSink;
        use crate::dsp::{AudioProcessor, DspUpdate};
        use crate::fake::{FakeBackend, FakeMonitorSink};
        use nv_dsp::{ListenStage, StageId};

        nv_dsp::prepare_audio_thread();
        let mut proc = AudioProcessor::new(48_000, 1).unwrap();
        // Enable NoiseReduction (20 ms = 960 samples latency) and DeEsser with ListenStage.
        let mut settings = nv_dsp::ChainSettings::bypass_all();
        settings.noise_reduction.enabled = true;
        settings.de_esser.enabled = true;
        proc.apply_update(DspUpdate::SetChain {
            channel: 0,
            settings,
            slot: None,
        });
        assert!(proc.max_latency_ms() >= 19.0);

        let frames = 960usize; // 20 ms block: denoiser warm-up latency
        let raw: Vec<f32> = (0..frames)
            .map(|n| 0.1 * (TAU * 1000.0 * n as f64 / 48_000.0).sin() as f32)
            .collect();

        // Direct mode skips heavy denoiser latency: audio appears immediately after soft-start.
        let (ring_tx, ring_rx) = rtrb::RingBuffer::<f32>::new(4096 * 2);
        let mut sink =
            FakeMonitorSink::new(FakeBackend::default_headphones_output(), 5.33, ring_rx);
        let mut bridge = MonitorBridge::new(48_000, 1);
        bridge.attach_for_test(MonitorMode::Direct, 0.0, ring_tx);

        let mut processed_block = Vec::new();
        proc.process_and_meter_with_monitor(&raw, |processed, mon_processed| {
            processed_block.extend_from_slice(processed);
            assert!(
                bridge
                    .process(&raw[..processed.len()], mon_processed)
                    .is_none()
            );
        });

        let mut direct_out = vec![0.0f32; frames * 2];
        let read = sink.pull_into(&mut direct_out);
        assert_eq!(read, frames * 2);
        // Sample 0 is ~0 due to soft-start, and by frame 500 Direct already has non-zero audio
        // (while Denoiser latency is 960 frames).
        assert!(direct_out[0].abs() < 0.002);
        assert!(direct_out[500 * 2].abs() > 0.01);

        // ProcessedLowLatency mode routes through the active voice chain + ListenStage without
        // altering the recorded/metered processed output.
        proc.apply_update(DspUpdate::SetListen {
            channel: 0,
            stage: Some(ListenStage::DeEsser),
        });
        let (ring_tx2, ring_rx2) = rtrb::RingBuffer::<f32>::new(8192 * 2);
        let mut sink2 =
            FakeMonitorSink::new(FakeBackend::default_headphones_output(), 5.33, ring_rx2);
        bridge.attach_for_test(MonitorMode::ProcessedLowLatency, 0.0, ring_tx2);

        // Feed a sibilant 7 kHz burst so the de-esser removes something audible into Listen.
        let sibilant: Vec<f32> = (0..2400)
            .map(|n| 0.25 * (TAU * 7000.0 * n as f64 / 48_000.0).sin() as f32)
            .collect();
        let mut recorded_with_listen = Vec::new();
        let mut mon_chunks = Vec::new();
        let mut raw_off = 0;
        proc.process_and_meter_with_monitor(&sibilant, |processed, mon_processed| {
            recorded_with_listen.extend_from_slice(processed);
            mon_chunks.extend_from_slice(mon_processed);
            bridge.process(&sibilant[raw_off..raw_off + processed.len()], mon_processed);
            raw_off += processed.len();
        });

        // Verify main processed signal matches a separate chain without ListenStage!
        let mut ref_proc = AudioProcessor::new(48_000, 1).unwrap();
        ref_proc.apply_update(DspUpdate::SetChain {
            channel: 0,
            settings,
            slot: None,
        });
        ref_proc.process_and_meter(&raw);
        let mut recorded_without_listen = Vec::new();
        ref_proc
            .process_and_meter_with(&sibilant, |p| recorded_without_listen.extend_from_slice(p));
        // Skip first block latency alignment: processed outputs are identical bit-for-bit.
        assert_eq!(recorded_with_listen, recorded_without_listen);
        assert_ne!(mon_chunks, recorded_with_listen);

        let mut out2 = Vec::new();
        sink2.drain_available(&mut out2);
        assert_eq!(out2.len(), sibilant.len() * 2);
        let _ = StageId::DeEsser;
    }

    #[test]
    fn monitor_bridge_ducks_and_mutes_on_feedback_without_escalating() {
        use crate::fake::{FakeBackend, FakeMonitorSink};

        let (ring_tx, ring_rx) = rtrb::RingBuffer::<f32>::new(48_000 * 4);
        let mut sink =
            FakeMonitorSink::new(FakeBackend::default_headphones_output(), 5.33, ring_rx);
        let mut bridge = MonitorBridge::new(48_000, 1);
        bridge.attach_for_test(MonitorMode::Direct, 0.0, ring_tx);

        // 1 second of sustained 0 dBFS howling feedback in chunks of 1600 frames.
        let mut tripped = None;
        let block: Vec<f32> = (0..1600)
            .map(|n| 0.95 * (TAU * 1500.0 * n as f64 / 48_000.0).sin() as f32)
            .collect();
        for _ in 0..30 {
            if let Some(reason) = bridge.process(&block, &block) {
                tripped = Some(reason);
            }
        }
        assert!(tripped.is_some_and(|r| r.contains("feedback")));
        assert!(bridge.is_feedback_tripped());
        assert!(!bridge.is_enabled());

        // Subsequent audio stays muted (all zeros after fade-out completes).
        let mut after = Vec::new();
        sink.drain_available(&mut after);
        assert!(!after.is_empty());

        // Feed another block after trip; bridge outputs silence (already faded out).
        let mut extra_buf = Vec::new();
        assert!(bridge.process(&block, &block).is_none());
        sink.drain_available(&mut extra_buf);
        assert!(extra_buf.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn monitor_bridge_mixes_preroll_and_deactivates_cleanly_on_completion() {
        use crate::backend::MonitorSink;
        use crate::fake::{FakeBackend, FakeMonitorSink};

        let (ring_tx, ring_rx) = rtrb::RingBuffer::<f32>::new(4096 * 2);
        let mut sink =
            FakeMonitorSink::new(FakeBackend::default_headphones_output(), 5.33, ring_rx);
        let mut bridge = MonitorBridge::new(48_000, 1);
        bridge.attach_for_test(MonitorMode::Direct, 0.0, ring_tx);

        // Pre-roll ring with 480 stereo frames of 0.5 amplitude (even while mic input is silent).
        let (mut pr_tx, pr_rx) = rtrb::RingBuffer::<f32>::new(480 * 2 + 16);
        for _ in 0..480 {
            pr_tx.push(0.5).unwrap();
            pr_tx.push(-0.5).unwrap();
        }
        bridge.apply_control(MonitorControl::StartPreroll {
            ring_rx: pr_rx,
            gain: 1.0,
        });
        assert!(bridge.is_preroll_active());

        // Drop producer so once all 480 frames are consumed, pre-roll deactivates naturally.
        drop(pr_tx);

        let silent_mic = vec![0.0f32; 480];
        assert!(bridge.process(&silent_mic, &silent_mic).is_none());

        let mut out = vec![0.0f32; 480 * 2];
        assert_eq!(sink.pull_into(&mut out), 480 * 2);
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert!((out[1] + 0.5).abs() < 1e-5);
        assert!((out[958] - 0.5).abs() < 1e-5);
        assert!((out[959] + 0.5).abs() < 1e-5);

        // Next block sees abandoned empty ring -> pre-roll marks inactive without allocating.
        assert!(bridge.process(&silent_mic, &silent_mic).is_none());
        assert!(!bridge.is_preroll_active());
        let mut tail = vec![0.0f32; 480 * 2];
        sink.pull_into(&mut tail);
        assert!(tail.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn monitor_bridge_disables_cleanly_when_output_ring_is_abandoned() {
        let (ring_tx, ring_rx) = rtrb::RingBuffer::<f32>::new(1024);
        let mut bridge = MonitorBridge::new(48_000, 1);
        bridge.attach_for_test(MonitorMode::Direct, -12.0, ring_tx);
        assert!(bridge.is_enabled());

        // Simulate output sink disappearing unexpectedly.
        drop(ring_rx);
        let audio = vec![0.1f32; 480];
        assert!(bridge.process(&audio, &audio).is_none());
        assert!(!bridge.is_enabled());
        assert!(bridge.take_sink_disconnected());
        assert!(!bridge.take_sink_disconnected());
        assert_eq!(bridge.dropped_frames(), 0);
    }
}
