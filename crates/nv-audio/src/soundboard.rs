//! Soundboard voice pool, lock-free mixer, RAM preload + `rtrb` streaming (`> 30 s`),
//! and playback-only `MonitorSink` driver (`D17.33`, `07-soundboard.md` §2–§4).
//!
//! # Real-time safety
//!
//! [`SoundboardMixer::process`] and [`SoundboardMixer::apply_control`] perform **zero heap
//! allocations, zero locks, and zero I/O**:
//! * Fixed preallocated [`MAX_VOICES`] (`16`) active slots + `MAX_VOICES` dying tail slots so
//!   stolen or retriggered voices fade out smoothly without delaying new triggers or clicking.
//! * Short clips (`<= 30 s`) live completely in `Arc<[f32]>` at 48 kHz stereo.
//! * Long clips (`> 30 s`) preload a 2 s `head: Arc<[f32]>` in RAM for 0 ms trigger latency and
//!   stream the remainder from a background `"nv-sb-stream"` thread over a lock-free `rtrb` ring.
//! * Finished `Arc`s and `rtrb::Consumer`s are moved into a preallocated `retired_tx` ring so
//!   not even deallocation occurs on the audio thread when `retired_tx` is attached.
//!
//! # Zero cost at idle
//!
//! When neither a playback-only lease (`Command::SoundboardOpen`) nor an active voice exists (and
//! no recording is running), no `"nv-soundboard"` or `"nv-sb-stream"` threads exist.

use crate::SAMPLE_RATE;
use crate::backend::{AudioBackend, AudioError, MonitorSink};
use crate::monitor::{DEFAULT_MONITOR_QUANTUM, MONITOR_RING_FRAMES};
use crate::playback::TakeWavReader;
use crate::proto::{ActivePadReport, PadAudioSpec, Report, SoundboardPlayMode};
use nv_dsp::{Limiter, LimiterParams, Stage, db_to_lin};
use std::collections::HashMap;
use std::f32::consts::PI;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

/// Maximum simultaneous active soundboard voices (`07-soundboard.md` §3.3).
pub const MAX_VOICES: usize = 16;

/// Clips up to this duration (30 s) are preloaded whole into RAM (`07-soundboard.md` §3.2).
pub const PRELOAD_LIMIT_SECS: u64 = 30;

/// Maximum stereo frames preloaded whole into RAM at [`SAMPLE_RATE`] (1,440,000 frames).
pub const PRELOAD_LIMIT_FRAMES: usize = SAMPLE_RATE as usize * PRELOAD_LIMIT_SECS as usize;

/// Preloaded head duration in seconds for long streaming clips (`> 30 s`).
pub const STREAM_HEAD_SECS: u64 = 2;

/// Preloaded head frames in RAM for long streaming clips (96,000 stereo frames).
pub const STREAM_HEAD_FRAMES: usize = SAMPLE_RATE as usize * STREAM_HEAD_SECS as usize;

/// Lock-free `rtrb` streaming ring capacity in stereo frames (2 seconds at 48 kHz).
pub const STREAM_RING_FRAMES: usize = SAMPLE_RATE as usize * 2;

/// Default fade-in duration in milliseconds (`07-soundboard.md` §3.3).
pub const DEFAULT_FADE_IN_MS: u64 = 5;

/// Default fade-out duration in milliseconds on stop or voice steal (`07-soundboard.md` §3.3).
pub const DEFAULT_FADE_OUT_MS: u64 = 150;

/// Fast crossfade-out duration in milliseconds when retriggering an active `OneShot` pad.
pub const RETRIGGER_XFADE_MS: u64 = 5;

/// The most frames of one block that reach the live "Norse Voice Mix" (a recording's blocks are
/// at most 4096; the playback worker's 512).
const VOICE_MIX_SCRATCH_FRAMES: usize = 8192;

/// Maximum allowed fade duration in milliseconds.
pub const MAX_FADE_MS: u64 = 10_000;

/// Bus parameter smoothing ramp duration in milliseconds (prevents clicks on mute/duck/gain).
const BUS_RAMP_MS: f32 = 10.0;

/// Minimum master bus gain in dB.
pub const MIN_MIX_GAIN_DB: f32 = -60.0;

/// Maximum master bus gain in dB.
pub const MAX_MIX_GAIN_DB: f32 = 12.0;

/// Minimum ducking attenuation in dB.
pub const MIN_DUCK_DB: f32 = -40.0;

/// Maximum ducking attenuation in dB.
pub const MAX_DUCK_DB: f32 = 0.0;

/// Stereo frames rendered per tick by the playback-only `"nv-soundboard"` worker (~10.67 ms).
pub const SOUNDBOARD_CHUNK_FRAMES: usize = 512;

/// Capacity of the lock-free control command ring from control thread to `SoundboardMixer`.
pub const CONTROL_RING_CAPACITY: usize = 128;

/// Capacity of the retired-resource return ring from audio thread to control thread.
pub const RETIRED_RING_CAPACITY: usize = 128;

/// Maximum pad identifier length stored inline without heap allocation.
pub const MAX_INLINE_PAD_ID: usize = 64;

fn err(msg: impl Into<String>) -> AudioError {
    AudioError(msg.into())
}

/// Fixed-capacity UTF-8 pad identifier stored inline so the audio thread never allocates or
/// frees `String`s.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InlinePadId {
    bytes: [u8; MAX_INLINE_PAD_ID],
    len: u8,
}

impl InlinePadId {
    /// Creates an [`InlinePadId`], truncating cleanly at a UTF-8 boundary if longer than 64 bytes.
    pub fn new(s: &str) -> Self {
        let mut bytes = [0u8; MAX_INLINE_PAD_ID];
        let mut cut = s.len().min(MAX_INLINE_PAD_ID);
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        bytes[..cut].copy_from_slice(&s.as_bytes()[..cut]);
        Self {
            bytes,
            len: cut as u8,
        }
    }

    /// Borrows the identifier as `&str`.
    pub fn as_str(&self) -> &str {
        let len = usize::from(self.len).min(MAX_INLINE_PAD_ID);
        std::str::from_utf8(&self.bytes[..len]).unwrap_or("")
    }
}

impl From<&str> for InlinePadId {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

impl std::fmt::Debug for InlinePadId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("InlinePadId").field(&self.as_str()).finish()
    }
}

/// Audio backing for a triggered voice.
pub enum VoiceSource {
    /// Entire trimmed clip preloaded in RAM (48 kHz interleaved stereo `f32`).
    Ram { samples: Arc<[f32]> },
    /// Long clip (`> 30 s`): first 2 s preloaded in RAM (`head`), remainder streamed via `rtrb`.
    Stream {
        head: Arc<[f32]>,
        ring_rx: rtrb::Consumer<f32>,
        stop_flag: Arc<AtomicBool>,
    },
}

/// Lock-free commands sent from the control loop to [`SoundboardMixer`].
pub enum SoundboardControl {
    Trigger {
        pad_id: InlinePadId,
        mode: SoundboardPlayMode,
        cue_only: bool,
        /// Also into the "Norse Voice Mix" source while it is on (the pad's switch, D17.33).
        to_voice_mix: bool,
        gain_lin: f32,
        fade_in_ms: u64,
        fade_out_ms: u64,
        duration_ms: Option<u64>,
        source: VoiceSource,
    },
    Release {
        pad_id: InlinePadId,
        fade_out_ms: Option<u64>,
    },
    Stop {
        pad_id: InlinePadId,
        fade_out_ms: Option<u64>,
    },
    StopAll {
        fade_out_ms: u64,
    },
    SetMix {
        gain_db: f32,
        mute: bool,
        duck_db: f32,
    },
    /// Attaches (or with `None` detaches) the ring into the live "Norse Voice Mix" (D17.54).
    /// Every block's voice-mix part goes in there, whoever owns the mixer.
    SetVoiceMixTap(Option<rtrb::Producer<f32>>),
}

/// Heap-backed handles retired from a finished voice and dropped off the audio thread.
pub struct RetiredVoice {
    _ram: Option<Arc<[f32]>>,
    _ring_rx: Option<rtrb::Consumer<f32>>,
    _stop_flag: Option<Arc<AtomicBool>>,
}

/// Summary of one [`SoundboardMixer::process`] block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MixActivity {
    /// True when at least one non-`cue_only` voice contributed audio to `mix_out`.
    pub mix_has_audio: bool,
    /// True when at least one voice (including `cue_only`) contributed audio to `monitor_out`.
    pub monitor_has_audio: bool,
    /// Number of active/dying voices remaining after this block.
    pub active_voices: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VoicePhase {
    Idle,
    FadingIn,
    Playing,
    FadingOut,
}

struct VoiceSlot {
    phase: VoicePhase,
    pad_id: InlinePadId,
    voice_id: u64,
    mode: SoundboardPlayMode,
    cue_only: bool,
    /// Also into the "Norse Voice Mix" source (unless `cue_only`).
    to_voice_mix: bool,
    gain_lin: f32,
    fade_in_step: f32,
    fade_out_ms: u64,
    fade_out_step: f32,
    env: f32,
    ram: Option<Arc<[f32]>>,
    ram_frame: usize,
    frames_played: u64,
    duration_ms: Option<u64>,
    ring_rx: Option<rtrb::Consumer<f32>>,
    stop_flag: Option<Arc<AtomicBool>>,
}

impl Default for VoiceSlot {
    fn default() -> Self {
        Self::idle()
    }
}

impl VoiceSlot {
    fn idle() -> Self {
        Self {
            phase: VoicePhase::Idle,
            pad_id: InlinePadId::new(""),
            voice_id: 0,
            mode: SoundboardPlayMode::OneShot,
            cue_only: false,
            to_voice_mix: true,
            gain_lin: 1.0,
            fade_in_step: 1.0,
            fade_out_ms: DEFAULT_FADE_OUT_MS,
            fade_out_step: 1.0,
            env: 0.0,
            ram: None,
            ram_frame: 0,
            frames_played: 0,
            duration_ms: None,
            ring_rx: None,
            stop_flag: None,
        }
    }

    fn is_idle(&self) -> bool {
        self.phase == VoicePhase::Idle
    }

    fn is_active_not_fading(&self) -> bool {
        matches!(self.phase, VoicePhase::FadingIn | VoicePhase::Playing)
    }

    #[allow(clippy::too_many_arguments)]
    fn start(
        &mut self,
        sample_rate: u32,
        voice_id: u64,
        pad_id: InlinePadId,
        mode: SoundboardPlayMode,
        cue_only: bool,
        gain_lin: f32,
        fade_in_ms: u64,
        fade_out_ms: u64,
        duration_ms: Option<u64>,
        source: VoiceSource,
    ) {
        let fade_in_ms = fade_in_ms.min(MAX_FADE_MS);
        let fade_out_ms = fade_out_ms.min(MAX_FADE_MS);
        let (ram, ring_rx, stop_flag) = match source {
            VoiceSource::Ram { samples } => (Some(samples), None, None),
            VoiceSource::Stream {
                head,
                ring_rx,
                stop_flag,
            } => (Some(head), Some(ring_rx), Some(stop_flag)),
        };
        let fade_in_step = ramp_step(sample_rate, fade_in_ms);
        let fade_out_step = ramp_step(sample_rate, fade_out_ms);
        self.pad_id = pad_id;
        self.voice_id = voice_id;
        self.mode = mode;
        self.cue_only = cue_only;
        self.gain_lin = if gain_lin.is_finite() {
            gain_lin.clamp(0.0, 16.0)
        } else {
            1.0
        };
        self.fade_in_step = fade_in_step;
        self.fade_out_ms = fade_out_ms;
        self.fade_out_step = fade_out_step;
        self.ram = ram;
        self.ram_frame = 0;
        self.frames_played = 0;
        self.duration_ms = duration_ms;
        self.ring_rx = ring_rx;
        self.stop_flag = stop_flag;
        if fade_in_ms == 0 {
            self.env = 1.0;
            self.phase = VoicePhase::Playing;
        } else {
            self.env = 0.0;
            self.phase = VoicePhase::FadingIn;
        }
    }

    fn begin_fade_out(&mut self, sample_rate: u32, fade_ms: u64) -> bool {
        if self.phase == VoicePhase::Idle {
            return false;
        }
        let fade_ms = fade_ms.min(MAX_FADE_MS);
        if fade_ms == 0 || self.env <= 0.0 {
            return true; // retire immediately
        }
        self.fade_out_step = ramp_step(sample_rate, fade_ms);
        self.phase = VoicePhase::FadingOut;
        false
    }

    fn retire(&mut self, retired_tx: &mut Option<rtrb::Producer<RetiredVoice>>) {
        if let Some(flag) = self.stop_flag.as_ref() {
            flag.store(true, Ordering::Release);
        }
        let retired = RetiredVoice {
            _ram: self.ram.take(),
            _ring_rx: self.ring_rx.take(),
            _stop_flag: self.stop_flag.take(),
        };
        if let Some(tx) = retired_tx.as_mut()
            && tx.slots() > 0
        {
            let _ = tx.push(retired);
        }
        self.phase = VoicePhase::Idle;
        self.env = 0.0;
        self.ram_frame = 0;
        self.frames_played = 0;
    }

    /// Reads the next stereo frame and applies envelope + voice gain.
    /// Returns `Some((l, r))` if the voice stays alive, or `None` when the clip has ended.
    #[inline]
    fn next_stereo_frame(&mut self) -> Option<(f32, f32)> {
        if self.phase == VoicePhase::Idle {
            return None;
        }

        let (raw_l, raw_r) = self.pull_raw_frame()?;

        match self.phase {
            VoicePhase::Idle => return None,
            VoicePhase::FadingIn => {
                self.env = (self.env + self.fade_in_step).min(1.0);
                if self.env >= 1.0 {
                    self.phase = VoicePhase::Playing;
                }
            }
            VoicePhase::Playing => {}
            VoicePhase::FadingOut => {
                self.env = (self.env - self.fade_out_step).max(0.0);
                if self.env <= 0.0 {
                    return None;
                }
            }
        }

        // Half-cosine S-curve shaping for click-free fade-in / fade-out.
        let shaped = if self.env >= 1.0 {
            1.0
        } else if self.env <= 0.0 {
            0.0
        } else {
            0.5 * (1.0 - (PI * self.env).cos())
        };
        let g = shaped * self.gain_lin;
        Some((raw_l * g, raw_r * g))
    }

    #[inline]
    fn pull_raw_frame(&mut self) -> Option<(f32, f32)> {
        if let Some(ram) = self.ram.as_ref() {
            let total_ram_frames = ram.len() / 2;
            if self.ram_frame < total_ram_frames {
                let idx = self.ram_frame * 2;
                let pair = (ram[idx], ram[idx + 1]);
                self.ram_frame += 1;
                self.frames_played += 1;
                if self.ram_frame >= total_ram_frames
                    && self.ring_rx.is_none()
                    && self.mode == SoundboardPlayMode::Loop
                {
                    self.ram_frame = 0;
                }
                return Some(pair);
            }
        }

        if let Some(rx) = self.ring_rx.as_mut() {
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
                self.frames_played += 1;
                return Some((l, r));
            }
            if rx.is_abandoned() {
                return None;
            }
            // Temporary ring underrun while reader catches up: stay alive with silence.
            return Some((0.0, 0.0));
        }

        None
    }
}

#[inline]
fn ramp_step(sample_rate: u32, ms: u64) -> f32 {
    if ms == 0 {
        return 1.0;
    }
    let frames = ((ms as f64 * 0.001 * f64::from(sample_rate.max(1)))
        .round()
        .max(1.0)) as f32;
    1.0 / frames
}

/// Real-time-safe soundboard voice pool (`MAX_VOICES = 16`) and stereo bus mixer.
///
/// Performs **zero heap allocations, zero locks, and zero I/O** in [`Self::process`].
pub struct SoundboardMixer {
    sample_rate: u32,
    voices: [VoiceSlot; MAX_VOICES],
    dying: [VoiceSlot; MAX_VOICES],
    next_voice_id: u64,
    ctrl_rx: Option<rtrb::Consumer<SoundboardControl>>,
    retired_tx: Option<rtrb::Producer<RetiredVoice>>,
    master_gain_target: f32,
    master_gain_cur: f32,
    mute: bool,
    mute_cur: f32,
    duck_gain_target: f32,
    duck_cur: f32,
    bus_ramp_step: f32,
    monitor_limiter: Limiter,
    /// The ring into the live "Norse Voice Mix", while it is on.
    voice_mix_tx: Option<rtrb::Producer<f32>>,
    /// Scratch for the voice-mix part of a block (allocated once, never on the audio thread).
    vm_scratch: Vec<f32>,
}

impl SoundboardMixer {
    /// Creates an idle preallocated mixer at `sample_rate` Hz.
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(1);
        let ramp_frames = (BUS_RAMP_MS * 0.001 * sr as f32).max(1.0);
        Self {
            sample_rate: sr,
            voices: std::array::from_fn(|_| VoiceSlot::idle()),
            dying: std::array::from_fn(|_| VoiceSlot::idle()),
            next_voice_id: 1,
            ctrl_rx: None,
            retired_tx: None,
            master_gain_target: 1.0,
            master_gain_cur: 1.0,
            mute: false,
            mute_cur: 1.0,
            duck_gain_target: 1.0,
            duck_cur: 1.0,
            bus_ramp_step: 1.0 / ramp_frames,
            monitor_limiter: Limiter::new_zero_lookahead(sr, 2, LimiterParams::default()),
            voice_mix_tx: None,
            vm_scratch: vec![0.0; VOICE_MIX_SCRATCH_FRAMES * 2],
        }
    }

    /// Creates a preallocated mixer wired to lock-free control and retired-resource rings.
    pub fn with_channels(
        sample_rate: u32,
        ctrl_rx: rtrb::Consumer<SoundboardControl>,
        retired_tx: rtrb::Producer<RetiredVoice>,
    ) -> Self {
        let mut mixer = Self::new(sample_rate);
        mixer.ctrl_rx = Some(ctrl_rx);
        mixer.retired_tx = Some(retired_tx);
        mixer
    }

    /// Attaches a lock-free control consumer after construction.
    pub fn set_control_rx(&mut self, ctrl_rx: rtrb::Consumer<SoundboardControl>) {
        self.ctrl_rx = Some(ctrl_rx);
    }

    /// Attaches a lock-free retired-voice producer so `Arc`/ring drops never occur on the RT thread.
    pub fn set_retired_tx(&mut self, retired_tx: rtrb::Producer<RetiredVoice>) {
        self.retired_tx = Some(retired_tx);
    }

    /// Number of currently active voice slots (`<= MAX_VOICES`).
    pub fn active_voice_count(&self) -> usize {
        self.voices.iter().filter(|v| !v.is_idle()).count()
    }

    /// Number of dying tail slots still fading out (`<= MAX_VOICES`).
    pub fn dying_voice_count(&self) -> usize {
        self.dying.iter().filter(|v| !v.is_idle()).count()
    }

    /// True if any active or dying voice is still producing audio.
    pub fn has_active_audio(&self) -> bool {
        self.active_voice_count() > 0 || self.dying_voice_count() > 0
    }

    /// Collects active voice progress reports into `out` (called from non-RT control/reporting thread).
    pub fn collect_active_reports(&self, out: &mut Vec<ActivePadReport>) {
        out.clear();
        let sr = u64::from(self.sample_rate.max(1));
        for slot in &self.voices {
            if slot.is_idle() {
                continue;
            }
            let pos_ms = slot.frames_played.saturating_mul(1000) / sr;
            out.push(ActivePadReport {
                pad_id: slot.pad_id.as_str().to_owned(),
                position_ms: pos_ms,
                duration_ms: slot.duration_ms,
                cue_only: slot.cue_only,
                fading_out: slot.phase == VoicePhase::FadingOut,
            });
        }
    }

    /// Applies one [`SoundboardControl`] command without heap allocations.
    ///
    /// Returns `true` if a `Trigger` started a new playback voice (used to emit
    /// `MarkerKind::Soundboard` when non-`cue_only` during recording).
    pub fn apply_control(&mut self, ctrl: SoundboardControl) -> bool {
        match ctrl {
            SoundboardControl::Trigger {
                pad_id,
                mode,
                cue_only,
                to_voice_mix,
                gain_lin,
                fade_in_ms,
                fade_out_ms,
                duration_ms,
                source,
            } => self.handle_trigger(
                pad_id,
                mode,
                cue_only,
                to_voice_mix,
                gain_lin,
                fade_in_ms,
                fade_out_ms,
                duration_ms,
                source,
            ),
            SoundboardControl::Release {
                pad_id,
                fade_out_ms,
            } => {
                for slot in &mut self.voices {
                    if slot.is_active_not_fading()
                        && slot.mode == SoundboardPlayMode::Hold
                        && slot.pad_id == pad_id
                    {
                        let ms = fade_out_ms.unwrap_or(slot.fade_out_ms);
                        if slot.begin_fade_out(self.sample_rate, ms) {
                            slot.retire(&mut self.retired_tx);
                        }
                    }
                }
                false
            }
            SoundboardControl::Stop {
                pad_id,
                fade_out_ms,
            } => {
                for slot in &mut self.voices {
                    if !slot.is_idle() && slot.pad_id == pad_id {
                        let ms = fade_out_ms.unwrap_or(slot.fade_out_ms);
                        if slot.begin_fade_out(self.sample_rate, ms) {
                            slot.retire(&mut self.retired_tx);
                        }
                    }
                }
                for slot in &mut self.dying {
                    if !slot.is_idle() && slot.pad_id == pad_id {
                        let retire_now = match fade_out_ms {
                            Some(0) => slot.begin_fade_out(self.sample_rate, 0),
                            Some(ms) => {
                                let clamped = ms.min(MAX_FADE_MS);
                                if ramp_step(self.sample_rate, clamped) > slot.fade_out_step {
                                    slot.begin_fade_out(self.sample_rate, clamped)
                                } else {
                                    false
                                }
                            }
                            None => false,
                        };
                        if retire_now {
                            slot.retire(&mut self.retired_tx);
                        }
                    }
                }
                false
            }
            SoundboardControl::StopAll { fade_out_ms } => {
                for slot in self.voices.iter_mut().chain(self.dying.iter_mut()) {
                    if !slot.is_idle() && slot.begin_fade_out(self.sample_rate, fade_out_ms) {
                        slot.retire(&mut self.retired_tx);
                    }
                }
                false
            }
            SoundboardControl::SetVoiceMixTap(tx) => {
                // The old producer's ring is still held by its consumer or already gone; this
                // runs only when the switch changes.
                self.voice_mix_tx = tx;
                false
            }
            SoundboardControl::SetMix {
                gain_db,
                mute,
                duck_db,
            } => {
                let gain_clamped = if gain_db.is_finite() {
                    gain_db.clamp(MIN_MIX_GAIN_DB, MAX_MIX_GAIN_DB)
                } else {
                    0.0
                };
                let duck_clamped = if duck_db.is_finite() {
                    duck_db.clamp(MIN_DUCK_DB, MAX_DUCK_DB)
                } else {
                    0.0
                };
                self.master_gain_target = db_to_lin(gain_clamped);
                self.mute = mute;
                self.duck_gain_target = db_to_lin(duck_clamped);
                false
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_trigger(
        &mut self,
        pad_id: InlinePadId,
        mode: SoundboardPlayMode,
        cue_only: bool,
        to_voice_mix: bool,
        gain_lin: f32,
        fade_in_ms: u64,
        fade_out_ms: u64,
        duration_ms: Option<u64>,
        source: VoiceSource,
    ) -> bool {
        // Toggle / Loop pads toggle off if already actively playing.
        if matches!(mode, SoundboardPlayMode::Toggle | SoundboardPlayMode::Loop) {
            for slot in &mut self.voices {
                if slot.is_active_not_fading() && slot.pad_id == pad_id {
                    let ms = fade_out_ms.min(MAX_FADE_MS);
                    if slot.begin_fade_out(self.sample_rate, ms) {
                        slot.retire(&mut self.retired_tx);
                    }
                    retire_unused_source(source, &mut self.retired_tx);
                    return false;
                }
            }
        }

        // Retrigger existing voice for the same pad (OneShot / Hold / fading Toggle): move old
        // instance into a dying tail slot for smooth 5 ms crossfade and reset playhead to frame 0.
        if let Some(idx) = self
            .voices
            .iter()
            .position(|v| !v.is_idle() && v.pad_id == pad_id)
        {
            self.move_slot_to_dying(idx, RETRIGGER_XFADE_MS);
            let vid = self.next_voice_id;
            self.next_voice_id = self.next_voice_id.wrapping_add(1);
            self.voices[idx].start(
                self.sample_rate,
                vid,
                pad_id,
                mode,
                cue_only,
                gain_lin,
                fade_in_ms,
                fade_out_ms,
                duration_ms,
                source,
            );
            self.voices[idx].to_voice_mix = to_voice_mix;
            return true;
        }

        // Find a free slot or steal the quietest dying / oldest active voice.
        let target_idx = if let Some(idx) = self.voices.iter().position(VoiceSlot::is_idle) {
            idx
        } else if let Some((idx, _)) = self
            .voices
            .iter()
            .enumerate()
            .filter(|(_, v)| v.phase == VoicePhase::FadingOut)
            .min_by(|(_, a), (_, b)| a.env.total_cmp(&b.env))
        {
            let fade_ms = self.voices[idx].fade_out_ms;
            self.move_slot_to_dying(idx, fade_ms);
            idx
        } else {
            let idx = self
                .voices
                .iter()
                .enumerate()
                .min_by_key(|(_, v)| v.voice_id)
                .map(|(i, _)| i)
                .unwrap_or(0);
            let fade_ms = self.voices[idx].fade_out_ms;
            self.move_slot_to_dying(idx, fade_ms);
            idx
        };

        let vid = self.next_voice_id;
        self.next_voice_id = self.next_voice_id.wrapping_add(1);
        self.voices[target_idx].start(
            self.sample_rate,
            vid,
            pad_id,
            mode,
            cue_only,
            gain_lin,
            fade_in_ms,
            fade_out_ms,
            duration_ms,
            source,
        );
        self.voices[target_idx].to_voice_mix = to_voice_mix;
        true
    }

    fn move_slot_to_dying(&mut self, voice_idx: usize, fade_ms: u64) {
        let mut old = std::mem::take(&mut self.voices[voice_idx]);
        if old.is_idle() {
            return;
        }
        if old.begin_fade_out(self.sample_rate, fade_ms) {
            old.retire(&mut self.retired_tx);
            return;
        }
        let dying_idx = if let Some(idx) = self.dying.iter().position(VoiceSlot::is_idle) {
            idx
        } else {
            let idx = self
                .dying
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| a.env.total_cmp(&b.env))
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.dying[idx].retire(&mut self.retired_tx);
            idx
        };
        self.dying[dying_idx] = old;
    }

    /// Drains pending lock-free control messages, sums active/dying voices into `mix_out`
    /// (excluding `cue_only`) and `monitor_out` (all voices, protected by `-1 dBFS` limiter),
    /// and retires finished voices with **zero heap allocations**.
    pub fn process(&mut self, mix_out: &mut [f32], monitor_out: &mut [f32]) -> MixActivity {
        if let Some(mut rx) = self.ctrl_rx.take() {
            while let Ok(ctrl) = rx.pop() {
                self.apply_control(ctrl);
            }
            self.ctrl_rx = Some(rx);
        }

        let frames = (mix_out.len() / 2).min(monitor_out.len() / 2);
        if frames == 0 {
            return MixActivity {
                mix_has_audio: false,
                monitor_has_audio: false,
                active_voices: self.active_voice_count() + self.dying_voice_count(),
            };
        }
        let samples = frames * 2;
        mix_out[..samples].fill(0.0);
        monitor_out[..samples].fill(0.0);

        let mut mix_has_audio = false;
        let mut monitor_has_audio = false;
        let mute_target = if self.mute { 0.0 } else { 1.0 };
        let vm_on = self
            .voice_mix_tx
            .as_ref()
            .is_some_and(|tx| !tx.is_abandoned());
        let vm_frames = if vm_on {
            frames.min(self.vm_scratch.len() / 2)
        } else {
            0
        };

        for f in 0..frames {
            self.master_gain_cur = step_toward(
                self.master_gain_cur,
                self.master_gain_target,
                self.bus_ramp_step,
            );
            self.mute_cur = step_toward(self.mute_cur, mute_target, self.bus_ramp_step);
            self.duck_cur = step_toward(self.duck_cur, self.duck_gain_target, self.bus_ramp_step);
            let bus_gain = self.master_gain_cur * self.mute_cur * self.duck_cur;

            let mut mix_l = 0.0f32;
            let mut mix_r = 0.0f32;
            let mut mon_l = 0.0f32;
            let mut mon_r = 0.0f32;
            let mut vm_l = 0.0f32;
            let mut vm_r = 0.0f32;

            for slot in self.voices.iter_mut().chain(self.dying.iter_mut()) {
                if slot.is_idle() {
                    continue;
                }
                match slot.next_stereo_frame() {
                    Some((l, r)) => {
                        monitor_has_audio = true;
                        mon_l += l;
                        mon_r += r;
                        if !slot.cue_only {
                            mix_has_audio = true;
                            mix_l += l;
                            mix_r += r;
                            if slot.to_voice_mix {
                                vm_l += l;
                                vm_r += r;
                            }
                        }
                    }
                    None => {
                        slot.retire(&mut self.retired_tx);
                    }
                }
            }

            let idx = f * 2;
            mix_out[idx] = mix_l * bus_gain;
            mix_out[idx + 1] = mix_r * bus_gain;
            monitor_out[idx] = mon_l * bus_gain;
            monitor_out[idx + 1] = mon_r * bus_gain;
            if f < vm_frames {
                self.vm_scratch[idx] = vm_l * bus_gain;
                self.vm_scratch[idx + 1] = vm_r * bus_gain;
            }
        }
        if vm_frames > 0
            && let Some(tx) = self.voice_mix_tx.as_mut()
        {
            let n = vm_frames * 2;
            // A full ring (the live mix is behind) drops this block; it never waits.
            if let Ok(mut chunk) = tx.write_chunk(n) {
                let (a, b) = chunk.as_mut_slices();
                let split = a.len().min(n);
                a[..split].copy_from_slice(&self.vm_scratch[..split]);
                b[..n - split].copy_from_slice(&self.vm_scratch[split..n]);
                chunk.commit_all();
            }
        }

        if monitor_has_audio {
            self.monitor_limiter.process(&mut monitor_out[..samples]);
        } else {
            // Keep limiter state clean when silent without allocating.
            self.monitor_limiter.reset();
        }

        MixActivity {
            mix_has_audio,
            monitor_has_audio,
            active_voices: self.active_voice_count() + self.dying_voice_count(),
        }
    }
}

#[inline]
fn step_toward(cur: f32, target: f32, step: f32) -> f32 {
    if cur < target {
        (cur + step).min(target)
    } else if cur > target {
        (cur - step).max(target)
    } else {
        target
    }
}

fn retire_unused_source(
    source: VoiceSource,
    retired_tx: &mut Option<rtrb::Producer<RetiredVoice>>,
) {
    let retired = match source {
        VoiceSource::Ram { samples } => RetiredVoice {
            _ram: Some(samples),
            _ring_rx: None,
            _stop_flag: None,
        },
        VoiceSource::Stream {
            head,
            ring_rx,
            stop_flag,
        } => {
            stop_flag.store(true, Ordering::Release);
            RetiredVoice {
                _ram: Some(head),
                _ring_rx: Some(ring_rx),
                _stop_flag: Some(stop_flag),
            }
        }
    };
    if let Some(tx) = retired_tx.as_mut()
        && tx.slots() > 0
    {
        let _ = tx.push(retired);
    }
}

// -----------------------------------------------------------------------------------------------
// Clip decoding, 48 kHz stereo conversion, and background `rtrb` streaming (> 30 s)
// -----------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum StreamFormat {
    Wav {
        trim_start_src: u64,
        head_end_src: u64,
        trim_end_src: u64,
        src_rate: u32,
        src_channels: u16,
    },
    Symphonia {
        trim_start_src: u64,
        head_end_src: u64,
        trim_end_src: Option<u64>,
        src_rate: u32,
    },
}

#[derive(Clone, Debug)]
struct StreamClipMeta {
    path: PathBuf,
    format: StreamFormat,
}

#[derive(Clone)]
enum PreparedClip {
    Ram {
        samples: Arc<[f32]>,
        duration_ms: u64,
    },
    Stream {
        head: Arc<[f32]>,
        meta: StreamClipMeta,
        duration_ms: u64,
    },
}

fn ms_to_frames(ms: u64, rate: u32) -> u64 {
    ((ms as f64) * 0.001 * f64::from(rate.max(1))).round() as u64
}

fn frames_to_ms(frames: u64, rate: u32) -> u64 {
    frames.saturating_mul(1000) / u64::from(rate.max(1))
}

fn resampled_frame_count(src_frames: u64, src_rate: u32, dst_rate: u32) -> u64 {
    if src_frames == 0 || src_rate == 0 || dst_rate == 0 {
        return 0;
    }
    if src_rate == dst_rate {
        return src_frames;
    }
    ((src_frames as f64 * f64::from(dst_rate) / f64::from(src_rate)).round() as u64).max(1)
}

fn append_as_stereo(interleaved: &[f32], channels: usize, out_stereo: &mut Vec<f32>) {
    if channels == 0 {
        return;
    }
    for frame in interleaved.chunks_exact(channels) {
        let (l, r) = match channels {
            1 => (frame[0], frame[0]),
            2 => (frame[0], frame[1]),
            n => {
                let (mut sl, mut sr, mut nl, mut nr) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
                for (i, &s) in frame[..n].iter().enumerate() {
                    if i % 2 == 0 {
                        sl += s;
                        nl += 1.0;
                    } else {
                        sr += s;
                        nr += 1.0;
                    }
                }
                (sl / nl.max(1.0), sr / nr.max(1.0))
            }
        };
        out_stereo.push(if l.is_finite() { l } else { 0.0 });
        out_stereo.push(if r.is_finite() { r } else { 0.0 });
    }
}

/// Stateful stereo linear resampler used both during preload and chunked `rtrb` streaming.
struct StereoResampler {
    src_rate: u32,
    dst_rate: u32,
    pos: f64,
    prev_l: f32,
    prev_r: f32,
    has_prev: bool,
}

impl StereoResampler {
    fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            src_rate: src_rate.max(1),
            dst_rate: dst_rate.max(1),
            pos: 0.0,
            prev_l: 0.0,
            prev_r: 0.0,
            has_prev: false,
        }
    }

    fn process(&mut self, src_stereo: &[f32], out_stereo: &mut Vec<f32>) {
        let frames = src_stereo.len() / 2;
        if frames == 0 {
            return;
        }
        if self.src_rate == self.dst_rate {
            out_stereo.extend_from_slice(&src_stereo[..frames * 2]);
            return;
        }
        let step = f64::from(self.src_rate) / f64::from(self.dst_rate);
        if !self.has_prev {
            self.prev_l = src_stereo[0];
            self.prev_r = src_stereo[1];
            self.has_prev = true;
            self.pos = 0.0;
        }

        // Handle fractional position in [-1.0, frames - 1) seamlessly across chunks.
        while self.pos < (frames as f64 - 1.0) {
            if self.pos < 0.0 {
                let frac = (self.pos + 1.0) as f32;
                let l = self.prev_l + (src_stereo[0] - self.prev_l) * frac;
                let r = self.prev_r + (src_stereo[1] - self.prev_r) * frac;
                out_stereo.push(l);
                out_stereo.push(r);
            } else {
                let idx = self.pos.floor() as usize;
                let frac = (self.pos - idx as f64) as f32;
                let next = (idx + 1).min(frames - 1);
                let l = src_stereo[idx * 2] + (src_stereo[next * 2] - src_stereo[idx * 2]) * frac;
                let r = src_stereo[idx * 2 + 1]
                    + (src_stereo[next * 2 + 1] - src_stereo[idx * 2 + 1]) * frac;
                out_stereo.push(l);
                out_stereo.push(r);
            }
            self.pos += step;
        }

        self.prev_l = src_stereo[(frames - 1) * 2];
        self.prev_r = src_stereo[(frames - 1) * 2 + 1];
        self.pos -= frames as f64;
    }
}

fn load_pad_clip(spec: &PadAudioSpec, target_rate: u32) -> Result<PreparedClip, AudioError> {
    if let Some(end_ms) = spec.trim_end_ms
        && spec.trim_start_ms >= end_ms
    {
        return Err(err(format!(
            "pad {:?}: trim_start_ms ({}) must be less than trim_end_ms ({end_ms})",
            spec.pad_id, spec.trim_start_ms
        )));
    }
    if !spec.path.is_file() {
        return Err(err(format!(
            "pad {:?}: cannot open {}: file not found",
            spec.pad_id,
            spec.path.display()
        )));
    }

    // Fast path for RIFF/RF64 WAV: header tells exact frame count without scanning the file.
    if let Ok(mut wav) = TakeWavReader::open(&spec.path) {
        return load_wav_clip(&mut wav, spec, target_rate);
    }

    load_symphonia_clip(spec, target_rate)
}

fn load_wav_clip(
    wav: &mut TakeWavReader,
    spec: &PadAudioSpec,
    target_rate: u32,
) -> Result<PreparedClip, AudioError> {
    let src_rate = wav.sample_rate().max(1);
    let src_ch = usize::from(wav.channels().max(1));
    let total_src = wav.frames();
    let trim_start_src = ms_to_frames(spec.trim_start_ms, src_rate).min(total_src);
    let trim_end_src = spec
        .trim_end_ms
        .map_or(total_src, |ms| ms_to_frames(ms, src_rate).min(total_src));
    if trim_end_src <= trim_start_src {
        return Err(err(format!(
            "pad {:?}: trimmed clip range is empty",
            spec.pad_id
        )));
    }
    let trimmed_src = trim_end_src - trim_start_src;
    let est_target = resampled_frame_count(trimmed_src, src_rate, target_rate);

    if est_target <= PRELOAD_LIMIT_FRAMES as u64 {
        let mut out_stereo = Vec::with_capacity(est_target as usize * 2);
        let mut raw = Vec::new();
        let mut chunk_stereo = Vec::new();
        let mut resampler = StereoResampler::new(src_rate, target_rate);
        let mut pos = trim_start_src;
        while pos < trim_end_src {
            let n = (trim_end_src - pos).min(8192);
            let got = wav.read_frames_into(pos, n, &mut raw)?;
            if got == 0 {
                break;
            }
            chunk_stereo.clear();
            append_as_stereo(&raw, src_ch, &mut chunk_stereo);
            resampler.process(&chunk_stereo, &mut out_stereo);
            pos += got;
        }
        let frames = out_stereo.len() / 2;
        if frames == 0 {
            return Err(err(format!(
                "pad {:?}: decoded clip contains zero frames",
                spec.pad_id
            )));
        }
        return Ok(PreparedClip::Ram {
            samples: Arc::from(out_stereo),
            duration_ms: frames_to_ms(frames as u64, target_rate),
        });
    }

    // Long WAV (> 30 s): preload first 2 seconds into `head`, stream the remainder over `rtrb`.
    let head_src = ms_to_frames(STREAM_HEAD_SECS * 1000, src_rate).min(trimmed_src);
    let mut head_stereo = Vec::with_capacity(STREAM_HEAD_FRAMES * 2);
    let mut raw = Vec::new();
    let mut chunk_stereo = Vec::new();
    let mut resampler = StereoResampler::new(src_rate, target_rate);
    let mut pos = trim_start_src;
    let head_end_src = trim_start_src + head_src;
    while pos < head_end_src {
        let n = (head_end_src - pos).min(8192);
        let got = wav.read_frames_into(pos, n, &mut raw)?;
        if got == 0 {
            break;
        }
        chunk_stereo.clear();
        append_as_stereo(&raw, src_ch, &mut chunk_stereo);
        resampler.process(&chunk_stereo, &mut head_stereo);
        pos += got;
    }
    if head_stereo.is_empty() {
        return Err(err(format!(
            "pad {:?}: failed to decode head of streaming WAV",
            spec.pad_id
        )));
    }
    let duration_ms = frames_to_ms(est_target, target_rate);
    Ok(PreparedClip::Stream {
        head: Arc::from(head_stereo),
        meta: StreamClipMeta {
            path: spec.path.clone(),
            format: StreamFormat::Wav {
                trim_start_src,
                head_end_src,
                trim_end_src,
                src_rate,
                src_channels: src_ch as u16,
            },
        },
        duration_ms,
    })
}

fn load_symphonia_clip(spec: &PadAudioSpec, target_rate: u32) -> Result<PreparedClip, AudioError> {
    let file = File::open(&spec.path).map_err(|e| {
        err(format!(
            "pad {:?}: cannot open {}: {e}",
            spec.pad_id,
            spec.path.display()
        ))
    })?;
    let mut hint = Hint::new();
    if let Some(ext) = spec.path.extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| {
            err(format!(
                "pad {:?}: unsupported or corrupt audio ({e})",
                spec.pad_id
            ))
        })?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| err(format!("pad {:?}: no audio track found", spec.pad_id)))?;
    let track_id = track.id;
    let header_frames = track.num_frames;
    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or_else(|| {
            err(format!(
                "pad {:?}: missing audio codec parameters",
                spec.pad_id
            ))
        })?;
    let header_rate = audio_params.sample_rate;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(audio_params, &AudioDecoderOptions::default())
        .map_err(|e| {
            err(format!(
                "pad {:?}: unsupported audio codec ({e})",
                spec.pad_id
            ))
        })?;

    let mut out_stereo = Vec::new();
    let mut tmp = Vec::new();
    let mut chunk_stereo = Vec::new();
    let mut src_rate_known = header_rate;
    let mut resampler: Option<StereoResampler> = None;
    let mut src_pos = 0u64;
    let mut head_end_src = None;
    let mut head_out_frames = 0usize;
    let mut is_streaming = false;

    while let Some(packet) = format
        .next_packet()
        .map_err(|e| err(format!("pad {:?}: audio read error ({e})", spec.pad_id)))?
    {
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(buf) => {
                let rate = buf.spec().rate().max(1);
                let ch = buf.spec().channels().count().max(1);
                src_rate_known.get_or_insert(rate);
                let trim_start_src = ms_to_frames(spec.trim_start_ms, rate);
                let trim_end_src = spec.trim_end_ms.map(|ms| ms_to_frames(ms, rate));
                let pkt_frames = buf.frames() as u64;
                let pkt_end = src_pos + pkt_frames;

                tmp.resize(buf.samples_interleaved(), 0.0);
                buf.copy_to_slice_interleaved(&mut tmp);

                if pkt_end > trim_start_src && trim_end_src.is_none_or(|end| src_pos < end) {
                    let lo = trim_start_src.saturating_sub(src_pos) as usize;
                    let hi = trim_end_src.map_or(pkt_frames, |end| {
                        end.saturating_sub(src_pos).min(pkt_frames)
                    }) as usize;
                    if hi > lo {
                        let slice = &tmp[lo * ch..hi * ch];
                        chunk_stereo.clear();
                        append_as_stereo(slice, ch, &mut chunk_stereo);
                        let rs = resampler
                            .get_or_insert_with(|| StereoResampler::new(rate, target_rate));
                        rs.process(&chunk_stereo, &mut out_stereo);

                        if head_end_src.is_none() && out_stereo.len() / 2 >= STREAM_HEAD_FRAMES {
                            head_end_src = Some(src_pos + hi as u64);
                            head_out_frames = out_stereo.len() / 2;
                        }
                    }
                }
                src_pos = pkt_end;

                if out_stereo.len() / 2 > PRELOAD_LIMIT_FRAMES {
                    is_streaming = true;
                    break;
                }
                if let Some(end) = trim_end_src
                    && src_pos >= end
                {
                    break;
                }
            }
            Err(SymError::DecodeError(_)) => continue,
            Err(e) => {
                return Err(err(format!(
                    "pad {:?}: audio decode error ({e})",
                    spec.pad_id
                )));
            }
        }
    }

    let frames = out_stereo.len() / 2;
    if frames == 0 {
        return Err(err(format!(
            "pad {:?}: decoded clip contains zero frames",
            spec.pad_id
        )));
    }

    if !is_streaming {
        return Ok(PreparedClip::Ram {
            samples: Arc::from(out_stereo),
            duration_ms: frames_to_ms(frames as u64, target_rate),
        });
    }

    let src_rate = src_rate_known.unwrap_or(target_rate).max(1);
    let trim_start_src = ms_to_frames(spec.trim_start_ms, src_rate);
    let trim_end_src = spec.trim_end_ms.map(|ms| ms_to_frames(ms, src_rate));
    let head_frames = if head_out_frames > 0 {
        (head_out_frames * 2).min(out_stereo.len())
    } else {
        (STREAM_HEAD_FRAMES * 2).min(out_stereo.len())
    };
    let head: Arc<[f32]> = Arc::from(&out_stereo[..head_frames]);
    let head_end =
        head_end_src.unwrap_or(trim_start_src + ms_to_frames(STREAM_HEAD_SECS * 1000, src_rate));
    let est_duration_ms = match (header_frames, trim_end_src) {
        (Some(total), Some(end)) => {
            let trimmed = end.min(total).saturating_sub(trim_start_src);
            frames_to_ms(trimmed, src_rate)
        }
        (Some(total), None) => {
            let trimmed = total.saturating_sub(trim_start_src);
            frames_to_ms(trimmed, src_rate)
        }
        (None, Some(end)) => frames_to_ms(end.saturating_sub(trim_start_src), src_rate),
        (None, None) => PRELOAD_LIMIT_SECS * 1000,
    };

    Ok(PreparedClip::Stream {
        head,
        meta: StreamClipMeta {
            path: spec.path.clone(),
            format: StreamFormat::Symphonia {
                trim_start_src,
                head_end_src: head_end,
                trim_end_src,
                src_rate,
            },
        },
        duration_ms: est_duration_ms,
    })
}

fn spawn_stream_reader(
    meta: StreamClipMeta,
    target_rate: u32,
    looping: bool,
    mut ring_tx: rtrb::Producer<f32>,
    stop_flag: Arc<AtomicBool>,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("nv-sb-stream".into())
        .spawn(move || {
            stream_reader_loop(&meta, target_rate, looping, &mut ring_tx, &stop_flag);
        })
}

fn push_stereo_to_ring(
    samples: &[f32],
    ring_tx: &mut rtrb::Producer<f32>,
    stop_flag: &AtomicBool,
) -> bool {
    let mut offset = 0usize;
    let total = (samples.len() / 2) * 2;
    while offset < total {
        if stop_flag.load(Ordering::Acquire) || ring_tx.is_abandoned() {
            return false;
        }
        let avail = (ring_tx.slots() / 2) * 2;
        if avail == 0 {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        let n = avail.min(total - offset);
        if let Ok(mut chunk) = ring_tx.write_chunk(n) {
            let (a, b) = chunk.as_mut_slices();
            let split = a.len().min(n);
            a[..split].copy_from_slice(&samples[offset..offset + split]);
            if split < n {
                b[..n - split].copy_from_slice(&samples[offset + split..offset + n]);
            }
            chunk.commit_all();
            offset += n;
        }
    }
    true
}

fn stream_reader_loop(
    meta: &StreamClipMeta,
    target_rate: u32,
    looping: bool,
    ring_tx: &mut rtrb::Producer<f32>,
    stop_flag: &AtomicBool,
) {
    let mut first_pass = true;
    loop {
        if stop_flag.load(Ordering::Acquire) || ring_tx.is_abandoned() {
            return;
        }
        let ok = match &meta.format {
            StreamFormat::Wav {
                trim_start_src,
                head_end_src,
                trim_end_src,
                src_rate,
                src_channels,
            } => {
                let start_from = if first_pass {
                    *head_end_src
                } else {
                    *trim_start_src
                };
                stream_wav_pass(
                    &meta.path,
                    start_from,
                    *trim_end_src,
                    *src_rate,
                    usize::from(*src_channels),
                    target_rate,
                    ring_tx,
                    stop_flag,
                )
            }
            StreamFormat::Symphonia {
                trim_start_src,
                head_end_src,
                trim_end_src,
                src_rate,
            } => {
                let start_from = if first_pass {
                    *head_end_src
                } else {
                    *trim_start_src
                };
                stream_symphonia_pass(
                    &meta.path,
                    start_from,
                    *trim_end_src,
                    *src_rate,
                    target_rate,
                    ring_tx,
                    stop_flag,
                )
            }
        };
        first_pass = false;
        if !ok || !looping || stop_flag.load(Ordering::Acquire) || ring_tx.is_abandoned() {
            return;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_wav_pass(
    path: &Path,
    start_src: u64,
    end_src: u64,
    src_rate: u32,
    src_ch: usize,
    target_rate: u32,
    ring_tx: &mut rtrb::Producer<f32>,
    stop_flag: &AtomicBool,
) -> bool {
    let Ok(mut wav) = TakeWavReader::open(path) else {
        return false;
    };
    let mut raw = Vec::new();
    let mut chunk_stereo = Vec::new();
    let mut out_stereo = Vec::new();
    let mut resampler = StereoResampler::new(src_rate, target_rate);
    let mut pos = start_src;
    while pos < end_src {
        if stop_flag.load(Ordering::Acquire) || ring_tx.is_abandoned() {
            return false;
        }
        let n = (end_src - pos).min(4096);
        let Ok(got) = wav.read_frames_into(pos, n, &mut raw) else {
            return false;
        };
        if got == 0 {
            break;
        }
        chunk_stereo.clear();
        out_stereo.clear();
        append_as_stereo(&raw, src_ch, &mut chunk_stereo);
        resampler.process(&chunk_stereo, &mut out_stereo);
        if !push_stereo_to_ring(&out_stereo, ring_tx, stop_flag) {
            return false;
        }
        pos += got;
    }
    true
}

fn stream_symphonia_pass(
    path: &Path,
    start_src: u64,
    end_src: Option<u64>,
    fallback_rate: u32,
    target_rate: u32,
    ring_tx: &mut rtrb::Producer<f32>,
    stop_flag: &AtomicBool,
) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let Ok(mut format) = symphonia::default::get_probe().probe(
        &hint,
        mss,
        FormatOptions::default(),
        MetadataOptions::default(),
    ) else {
        return false;
    };
    let Some(track) = format.default_track(TrackType::Audio) else {
        return false;
    };
    let track_id = track.id;
    let Some(audio_params) = track.codec_params.as_ref().and_then(|p| p.audio()) else {
        return false;
    };
    let Ok(mut decoder) = symphonia::default::get_codecs()
        .make_audio_decoder(audio_params, &AudioDecoderOptions::default())
    else {
        return false;
    };

    let mut tmp = Vec::new();
    let mut chunk_stereo = Vec::new();
    let mut out_stereo = Vec::new();
    let mut resampler = StereoResampler::new(
        audio_params.sample_rate.unwrap_or(fallback_rate),
        target_rate,
    );
    let mut src_pos = 0u64;

    loop {
        if stop_flag.load(Ordering::Acquire) || ring_tx.is_abandoned() {
            return false;
        }
        let Ok(Some(packet)) = format.next_packet() else {
            return true;
        };
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(buf) => {
                let ch = buf.spec().channels().count().max(1);
                let pkt_frames = buf.frames() as u64;
                let pkt_end = src_pos + pkt_frames;
                if pkt_end > start_src && end_src.is_none_or(|e| src_pos < e) {
                    tmp.resize(buf.samples_interleaved(), 0.0);
                    buf.copy_to_slice_interleaved(&mut tmp);
                    let lo = start_src.saturating_sub(src_pos) as usize;
                    let hi = end_src
                        .map_or(pkt_frames, |e| e.saturating_sub(src_pos).min(pkt_frames))
                        as usize;
                    if hi > lo {
                        chunk_stereo.clear();
                        out_stereo.clear();
                        append_as_stereo(&tmp[lo * ch..hi * ch], ch, &mut chunk_stereo);
                        resampler.process(&chunk_stereo, &mut out_stereo);
                        if !push_stereo_to_ring(&out_stereo, ring_tx, stop_flag) {
                            return false;
                        }
                    }
                }
                src_pos = pkt_end;
                if let Some(e) = end_src
                    && src_pos >= e
                {
                    return true;
                }
            }
            Err(SymError::DecodeError(_)) => continue,
            Err(_) => return false,
        }
    }
}

// -----------------------------------------------------------------------------------------------
// EngineSoundboard: bank cache, playback-only worker, and recording handoff
// -----------------------------------------------------------------------------------------------

struct LoadedPad {
    spec: PadAudioSpec,
    clip: PreparedClip,
    base_gain_lin: f32,
}

/// Soundboard state shared with [`crate::recorder::EngineRecorder`] during active recordings so
/// `Soundboard.wav`, `Mix.wav`, `MarkerKind::Soundboard`, and `Monitor` stay sample-locked.
pub struct RecordingSoundboard {
    pub mixer: SoundboardMixer,
    pub mixer_return: Arc<Mutex<Option<SoundboardMixer>>>,
    pub bank_id: Option<String>,
    pub active_voices: Arc<AtomicUsize>,
    pub monitor_tx: Option<rtrb::Producer<f32>>,
    pub monitor_sink: Option<Box<dyn MonitorSink>>,
    pub ever_drained: bool,
    pub last_slots: usize,
    pub mix_scratch: Vec<f32>,
    pub mon_scratch: Vec<f32>,
    pub active_reports: Vec<ActivePadReport>,
    pub last_report_at: Instant,
    pub was_active: bool,
}

impl RecordingSoundboard {
    /// Returns the `SoundboardMixer` back to [`EngineSoundboard`] when recording finishes.
    pub fn return_mixer(self) {
        drop(self.monitor_tx);
        drop(self.monitor_sink);
        *self.mixer_return.lock().unwrap_or_else(|p| p.into_inner()) = Some(self.mixer);
    }
}

struct SoundboardWorker {
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// Control-thread manager for the engine's soundboard subsystem.
pub struct EngineSoundboard {
    bank_id: Option<String>,
    pads: HashMap<String, LoadedPad>,
    mixer_slot: Arc<Mutex<Option<SoundboardMixer>>>,
    ctrl_tx: rtrb::Producer<SoundboardControl>,
    retired_rx: rtrb::Consumer<RetiredVoice>,
    stream_threads: Vec<(Arc<AtomicBool>, JoinHandle<()>)>,
    active_voices: Arc<AtomicUsize>,
    lease_open: bool,
    sink_name: Option<String>,
    worker: Option<SoundboardWorker>,
}

impl Default for EngineSoundboard {
    fn default() -> Self {
        Self::new()
    }
}

impl EngineSoundboard {
    /// Creates an idle [`EngineSoundboard`] with **zero background threads** and **zero streams**.
    pub fn new() -> Self {
        let (ctrl_tx, ctrl_rx) = rtrb::RingBuffer::new(CONTROL_RING_CAPACITY);
        let (retired_tx, retired_rx) = rtrb::RingBuffer::new(RETIRED_RING_CAPACITY);
        let mixer = SoundboardMixer::with_channels(SAMPLE_RATE, ctrl_rx, retired_tx);
        Self {
            bank_id: None,
            pads: HashMap::new(),
            mixer_slot: Arc::new(Mutex::new(Some(mixer))),
            ctrl_tx,
            retired_rx,
            stream_threads: Vec::new(),
            active_voices: Arc::new(AtomicUsize::new(0)),
            lease_open: false,
            sink_name: None,
            worker: None,
        }
    }

    /// True when the playback-only lease is open (`SoundboardOpen` without `SoundboardClose`).
    pub fn is_lease_open(&self) -> bool {
        self.lease_open
    }

    /// Reaps finished `"nv-sb-stream"` threads and drops retired voice resources off the RT thread.
    pub fn maintain(&mut self) {
        self.drain_retired();
        self.reap_finished_streams();
        self.reap_worker_if_finished();
    }

    fn drain_retired(&mut self) {
        while let Ok(retired) = self.retired_rx.pop() {
            drop(retired);
        }
    }

    fn reap_finished_streams(&mut self) {
        let mut i = 0;
        while i < self.stream_threads.len() {
            if self.stream_threads[i].1.is_finished() {
                let (_, handle) = self.stream_threads.swap_remove(i);
                let _ = handle.join();
            } else {
                i += 1;
            }
        }
    }

    fn reap_worker_if_finished(&mut self) {
        let done = self
            .worker
            .as_ref()
            .is_some_and(|w| w.finished.load(Ordering::Acquire));
        if done
            && let Some(mut w) = self.worker.take()
            && let Some(h) = w.thread.take()
        {
            let _ = h.join();
        }
    }

    /// Loads a bank of pads on the control thread; broken pads emit [`Report::SoundboardError`]
    /// via `emit` without stopping the engine or affecting valid pads.
    pub fn load_bank<F>(&mut self, bank_id: String, specs: Vec<PadAudioSpec>, mut emit: F)
    where
        F: FnMut(&Report) -> bool,
    {
        self.maintain();
        self.bank_id = Some(bank_id);
        self.pads.clear();
        for spec in specs {
            match load_pad_clip(&spec, SAMPLE_RATE) {
                Ok(clip) => {
                    let base_gain_lin = if spec.gain_db.is_finite() {
                        db_to_lin(spec.gain_db.clamp(-60.0, 24.0))
                    } else {
                        1.0
                    };
                    self.pads.insert(
                        spec.pad_id.clone(),
                        LoadedPad {
                            spec,
                            clip,
                            base_gain_lin,
                        },
                    );
                }
                Err(e) => {
                    let _ = emit(&Report::SoundboardError {
                        pad_id: Some(spec.pad_id),
                        message: e.0,
                    });
                }
            }
        }
    }

    /// Adds (or replaces) one pad in the loaded set and leaves the others as they are.
    pub fn put_pad<F>(&mut self, spec: PadAudioSpec, mut emit: F)
    where
        F: FnMut(&Report) -> bool,
    {
        self.maintain();
        match load_pad_clip(&spec, SAMPLE_RATE) {
            Ok(clip) => {
                let base_gain_lin = if spec.gain_db.is_finite() {
                    db_to_lin(spec.gain_db.clamp(-60.0, 24.0))
                } else {
                    1.0
                };
                self.pads.insert(
                    spec.pad_id.clone(),
                    LoadedPad {
                        spec,
                        clip,
                        base_gain_lin,
                    },
                );
            }
            Err(e) => {
                let _ = emit(&Report::SoundboardError {
                    pad_id: Some(spec.pad_id),
                    message: e.0,
                });
            }
        }
    }

    /// Opens the playback-only lease (starts `"nv-soundboard"` + `MonitorSink` when not recording).
    pub fn open_lease<F>(
        &mut self,
        backend: &mut dyn AudioBackend,
        sink: Option<String>,
        recording_active: bool,
        emit: F,
    ) -> Result<(), AudioError>
    where
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.maintain();
        let sink_changed = self.sink_name != sink;
        self.sink_name = sink;
        self.lease_open = true;
        if recording_active {
            return Ok(());
        }
        if sink_changed && self.worker.is_some() {
            self.stop_worker();
        }
        self.ensure_worker_running(backend, emit)
    }

    /// Releases the playback-only lease and tears down the playback-only worker & `MonitorSink`
    /// when idle (returning to zero threads and zero PipeWire streams).
    pub fn close_lease(&mut self, recording_active: bool) {
        self.lease_open = false;
        self.maintain();
        if !recording_active {
            let _ = self.ctrl_tx.push(SoundboardControl::StopAll {
                fade_out_ms: DEFAULT_FADE_OUT_MS,
            });
            self.stop_worker();
            self.stop_all_streams();
        }
    }

    /// Prepares a [`SoundboardControl::Trigger`] for `pad_id` (spawning a `"nv-sb-stream"`
    /// reader thread for `> 30 s` clips). Returns `(control, Option<marker_label>)` where
    /// `marker_label` is `Some` iff the effective `cue_only` is `false`.
    pub fn prepare_play(
        &mut self,
        pad_id: &str,
        cue_only: Option<bool>,
        gain_db: f32,
        mode: Option<SoundboardPlayMode>,
    ) -> Result<(SoundboardControl, Option<String>), AudioError> {
        self.maintain();
        let Some(entry) = self.pads.get(pad_id) else {
            return Err(err(format!("soundboard pad {:?} is not loaded", pad_id)));
        };
        let eff_cue = cue_only.unwrap_or(entry.spec.cue_only);
        let eff_mode = mode.unwrap_or(entry.spec.mode);
        let extra_lin = if gain_db.is_finite() {
            db_to_lin(gain_db.clamp(-60.0, 24.0))
        } else {
            1.0
        };
        let total_gain_lin = (entry.base_gain_lin * extra_lin).clamp(0.0, 16.0);

        let (source, duration_ms) = match &entry.clip {
            PreparedClip::Ram {
                samples,
                duration_ms,
            } => (
                VoiceSource::Ram {
                    samples: Arc::clone(samples),
                },
                Some(*duration_ms),
            ),
            PreparedClip::Stream {
                head,
                meta,
                duration_ms,
            } => {
                let (ring_tx, ring_rx) = rtrb::RingBuffer::new(STREAM_RING_FRAMES * 2);
                let stop_flag = Arc::new(AtomicBool::new(false));
                let handle = spawn_stream_reader(
                    meta.clone(),
                    SAMPLE_RATE,
                    eff_mode == SoundboardPlayMode::Loop,
                    ring_tx,
                    Arc::clone(&stop_flag),
                )
                .map_err(|e| err(format!("could not start soundboard stream reader: {e}")))?;
                self.stream_threads.push((Arc::clone(&stop_flag), handle));
                (
                    VoiceSource::Stream {
                        head: Arc::clone(head),
                        ring_rx,
                        stop_flag,
                    },
                    Some(*duration_ms),
                )
            }
        };

        let ctrl = SoundboardControl::Trigger {
            pad_id: InlinePadId::new(&entry.spec.pad_id),
            mode: eff_mode,
            cue_only: eff_cue,
            to_voice_mix: entry.spec.voice_mix,
            gain_lin: total_gain_lin,
            fade_in_ms: entry.spec.fade_in_ms,
            fade_out_ms: entry.spec.fade_out_ms,
            duration_ms,
            source,
        };
        let marker_label = (!eff_cue).then(|| entry.spec.label.clone());
        Ok((ctrl, marker_label))
    }

    /// Sends a prepared control command when NOT recording, spinning up the playback-only worker
    /// on demand for triggers if it is not already running.
    pub fn send_playback_only<F>(
        &mut self,
        backend: &mut dyn AudioBackend,
        ctrl: SoundboardControl,
        is_trigger: bool,
        emit: F,
    ) -> Result<(), AudioError>
    where
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.maintain();
        if is_trigger {
            self.ensure_worker_running(backend, emit)?;
        }
        if self.ctrl_tx.push(ctrl).is_err() {
            return Err(err("soundboard command queue is full"));
        }
        Ok(())
    }

    /// Stops `"nv-soundboard"` playback-only worker (keeping loaded pads and `SoundboardMixer`
    /// state) and hands the mixer + optional `MonitorSink` to [`crate::recorder::EngineRecorder`].
    pub fn take_for_recording(
        &mut self,
        backend: &mut dyn AudioBackend,
    ) -> Result<RecordingSoundboard, AudioError> {
        self.stop_worker();
        self.drain_retired();
        let mixer = self
            .mixer_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .ok_or_else(|| err("soundboard mixer is busy"))?;

        let (monitor_tx, monitor_sink) =
            open_soundboard_monitor(backend, self.sink_name.as_deref());
        let last_slots = monitor_tx.as_ref().map_or(0, rtrb::Producer::slots);

        Ok(RecordingSoundboard {
            mixer,
            mixer_return: Arc::clone(&self.mixer_slot),
            bank_id: self.bank_id.clone(),
            active_voices: Arc::clone(&self.active_voices),
            monitor_tx,
            monitor_sink,
            ever_drained: false,
            last_slots,
            mix_scratch: vec![0.0; 4096 * 2],
            mon_scratch: vec![0.0; 4096 * 2],
            active_reports: Vec::new(),
            last_report_at: Instant::now(),
            was_active: false,
        })
    }

    /// Called after recording finishes to restart `"nv-soundboard"` if a playback-only lease is
    /// still open or voices are still fading out.
    pub fn resume_after_recording<F>(
        &mut self,
        backend: &mut dyn AudioBackend,
        emit: F,
    ) -> Result<(), AudioError>
    where
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.maintain();
        if self.lease_open || self.active_voices.load(Ordering::Acquire) > 0 {
            self.ensure_worker_running(backend, emit)?;
        }
        Ok(())
    }

    /// Sends the soundboard into the live "Norse Voice Mix" (`Some`), or stops that (`None`).
    /// Reaches the mixer through its control ring, wherever it runs (worker or recording).
    pub fn set_voice_mix_tap(&mut self, tx: Option<rtrb::Producer<f32>>) {
        if self
            .ctrl_tx
            .push(SoundboardControl::SetVoiceMixTap(tx))
            .is_err()
        {
            eprintln!(
                "norse-voice-engine: the soundboard command queue is full; its sounds may not \
                 reach the Norse Voice Mix"
            );
        }
    }

    /// Stops all voices, joins all workers and streaming readers, and drops all PipeWire sinks.
    pub fn shutdown(&mut self) {
        self.lease_open = false;
        let _ = self
            .ctrl_tx
            .push(SoundboardControl::StopAll { fade_out_ms: 0 });
        self.stop_worker();
        self.stop_all_streams();
        self.drain_retired();
    }

    fn ensure_worker_running<F>(
        &mut self,
        backend: &mut dyn AudioBackend,
        emit: F,
    ) -> Result<(), AudioError>
    where
        F: FnMut(&Report) -> bool + Send + 'static,
    {
        self.reap_worker_if_finished();
        if self.worker.is_some() {
            return Ok(());
        }
        let Some(mixer) = self
            .mixer_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        else {
            return Err(err("soundboard mixer is currently owned by recorder"));
        };

        let (ring_tx, ring_rx) = rtrb::RingBuffer::<f32>::new(MONITOR_RING_FRAMES * 2);
        let sink = match backend.open_monitor_with_quantum(
            self.sink_name.as_deref(),
            ring_rx,
            DEFAULT_MONITOR_QUANTUM,
        ) {
            Ok(s) => s,
            Err(e) => {
                *self.mixer_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(mixer);
                return Err(e);
            }
        };

        let stop = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let stop_w = Arc::clone(&stop);
        let finished_w = Arc::clone(&finished);
        let mixer_slot = Arc::clone(&self.mixer_slot);
        let active_voices = Arc::clone(&self.active_voices);
        let bank_id = self.bank_id.clone();
        let stay_open = self.lease_open;

        let handle = std::thread::Builder::new()
            .name("nv-soundboard".into())
            .spawn(move || {
                soundboard_worker(
                    mixer,
                    mixer_slot,
                    sink,
                    ring_tx,
                    bank_id,
                    active_voices,
                    stay_open,
                    stop_w,
                    finished_w,
                    emit,
                );
            })
            .map_err(|e| err(format!("no thread for soundboard: {e}")))?;

        self.worker = Some(SoundboardWorker {
            stop,
            finished,
            thread: Some(handle),
        });
        Ok(())
    }

    fn stop_worker(&mut self) {
        self.reap_worker_if_finished();
        if let Some(mut w) = self.worker.take() {
            w.stop.store(true, Ordering::Release);
            if let Some(h) = w.thread.take() {
                h.thread().unpark();
                let _ = h.join();
            }
        }
    }

    fn stop_all_streams(&mut self) {
        for (flag, _) in &self.stream_threads {
            flag.store(true, Ordering::Release);
        }
        for (_, h) in self.stream_threads.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for EngineSoundboard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn open_soundboard_monitor(
    backend: &mut dyn AudioBackend,
    sink_name: Option<&str>,
) -> (Option<rtrb::Producer<f32>>, Option<Box<dyn MonitorSink>>) {
    let (tx, rx) = rtrb::RingBuffer::<f32>::new(MONITOR_RING_FRAMES * 2);
    match backend.open_monitor_with_quantum(sink_name, rx, DEFAULT_MONITOR_QUANTUM) {
        Ok(sink) => (Some(tx), Some(sink)),
        Err(e) => {
            eprintln!("norse-voice-engine: soundboard monitor output unavailable ({e})");
            (None, None)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn soundboard_worker<F: FnMut(&Report) -> bool>(
    mut mixer: SoundboardMixer,
    mixer_slot: Arc<Mutex<Option<SoundboardMixer>>>,
    sink: Box<dyn MonitorSink>,
    mut ring_tx: rtrb::Producer<f32>,
    bank_id: Option<String>,
    active_voices: Arc<AtomicUsize>,
    stay_open: bool,
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    mut emit: F,
) {
    nv_dsp::prepare_audio_thread();
    let chunk_samples = SOUNDBOARD_CHUNK_FRAMES * 2;
    let mut mix_buf = vec![0.0f32; chunk_samples];
    let mut mon_buf = vec![0.0f32; chunk_samples];
    let mut active_reports = Vec::with_capacity(MAX_VOICES);

    let ring_cap = ring_tx.slots().max(chunk_samples);
    let target_ahead = (SOUNDBOARD_CHUNK_FRAMES * 6 * 2).min(ring_cap);
    let mut last_slots = ring_tx.slots();
    let mut ever_drained = false;
    let chunk_dur =
        Duration::from_secs_f64(SOUNDBOARD_CHUNK_FRAMES as f64 / f64::from(SAMPLE_RATE));
    let report_interval = Duration::from_nanos(1_000_000_000 / nv_ipc::MAX_METER_RATE as u64);
    let mut last_report_at = Instant::now();
    let mut was_active = false;
    let mut prev_active_ids: Vec<String> = Vec::new();
    let mut next_tick = Instant::now();

    while !stop.load(Ordering::Acquire) {
        let cur_slots = ring_tx.slots();
        if cur_slots > last_slots {
            ever_drained = true;
        }
        last_slots = cur_slots;

        if ring_tx.is_abandoned() {
            break;
        }

        let queued = ring_cap.saturating_sub(ring_tx.slots());
        if queued >= target_ahead {
            if ever_drained {
                std::thread::park_timeout(Duration::from_millis(4));
                continue;
            }
            // When `FakeMonitorSink` is not drained continuously, pace at real-time cadence
            // and keep mixing without blocking once the ring fills.
            let now = Instant::now();
            if next_tick > now {
                std::thread::park_timeout(next_tick - now);
                continue;
            }
            next_tick = now + chunk_dur;
        }

        let activity = mixer.process(&mut mix_buf, &mut mon_buf);
        active_voices.store(activity.active_voices, Ordering::Release);

        // Only push audio to the output ring while voices are active (or when keeping a PipeWire
        // playback stream fed with silence while `stay_open` is active).
        if (activity.monitor_has_audio || stay_open) && ring_tx.slots() >= chunk_samples {
            if let Ok(mut wchunk) = ring_tx.write_chunk(chunk_samples) {
                let (a, b) = wchunk.as_mut_slices();
                let split = a.len().min(chunk_samples);
                a[..split].copy_from_slice(&mon_buf[..split]);
                if split < chunk_samples {
                    b[..chunk_samples - split].copy_from_slice(&mon_buf[split..chunk_samples]);
                }
                wchunk.commit_all();
            }
            last_slots = ring_tx.slots();
        }

        let now = Instant::now();
        if activity.active_voices > 0 {
            if !was_active || now.duration_since(last_report_at) >= report_interval {
                mixer.collect_active_reports(&mut active_reports);
                for prev_id in &prev_active_ids {
                    if !active_reports.iter().any(|r| r.pad_id == *prev_id) {
                        let _ = emit(&Report::SoundboardPadEnded {
                            bank_id: bank_id.clone(),
                            pad_id: prev_id.clone(),
                        });
                    }
                }
                prev_active_ids.clear();
                prev_active_ids.extend(active_reports.iter().map(|r| r.pad_id.clone()));
                let _ = emit(&Report::SoundboardState {
                    bank_id: bank_id.clone(),
                    active: active_reports.clone(),
                });
                last_report_at = now;
                was_active = true;
            }
        } else if was_active {
            for prev_id in prev_active_ids.drain(..) {
                let _ = emit(&Report::SoundboardPadEnded {
                    bank_id: bank_id.clone(),
                    pad_id: prev_id,
                });
            }
            let _ = emit(&Report::SoundboardState {
                bank_id: bank_id.clone(),
                active: Vec::new(),
            });
            was_active = false;
        }

        if !stay_open && activity.active_voices == 0 {
            break;
        }

        if !ever_drained {
            let now = Instant::now();
            if next_tick <= now {
                next_tick = now + chunk_dur;
            }
            let rem = next_tick.saturating_duration_since(Instant::now());
            if !rem.is_zero() {
                std::thread::park_timeout(rem);
            }
        }
    }

    if was_active {
        for prev_id in prev_active_ids.drain(..) {
            let _ = emit(&Report::SoundboardPadEnded {
                bank_id: bank_id.clone(),
                pad_id: prev_id,
            });
        }
        let _ = emit(&Report::SoundboardState {
            bank_id,
            active: Vec::new(),
        });
    }
    active_voices.store(0, Ordering::Release);
    drop(ring_tx);
    drop(sink);
    *mixer_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(mixer);
    finished.store(true, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_record::{BextInfo, CivilTime, Format as WavFormat, SampleFormat, WavWriter};
    use std::f64::consts::TAU;
    use std::fs;

    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir()
                .join(format!("nv-audio-sb-unit-{}-{n}-{tag}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_test_wav(path: &Path, rate: u32, channels: u16, samples: &[f32]) {
        let fmt = WavFormat {
            sample_format: SampleFormat::Float32,
            channels,
            rate,
        };
        let bext = BextInfo {
            description: "SB Test".into(),
            start: CivilTime {
                year: 2026,
                month: 12,
                day: 13,
                hour: 20,
                minute: 0,
                second: 0,
            },
            time_reference: 0,
        };
        let mut w = WavWriter::create(path, fmt, bext, nv_record::DEFAULT_RF64_LIMIT).unwrap();
        w.write_f32(samples).unwrap();
        w.finish(&[]).unwrap();
    }

    #[test]
    fn fade_in_5ms_fade_out_150ms_and_retrigger_have_no_clicks() {
        let mut mixer = SoundboardMixer::new(SAMPLE_RATE);
        let frames = 48_000;
        // Constant 0.5 DC stereo test clip so envelope shape is directly measurable.
        let dc: Arc<[f32]> = Arc::from(vec![0.5f32; frames * 2]);

        let started = mixer.apply_control(SoundboardControl::Trigger {
            pad_id: InlinePadId::new("beep"),
            mode: SoundboardPlayMode::OneShot,
            cue_only: false,
            to_voice_mix: true,
            gain_lin: 1.0,
            fade_in_ms: DEFAULT_FADE_IN_MS,
            fade_out_ms: DEFAULT_FADE_OUT_MS,
            duration_ms: Some(1000),
            source: VoiceSource::Ram {
                samples: Arc::clone(&dc),
            },
        });
        assert!(started);

        // 5 ms fade-in = 240 frames at 48 kHz.
        let mut mix = vec![0.0f32; 480 * 2];
        let mut mon = vec![0.0f32; 480 * 2];
        let act = mixer.process(&mut mix, &mut mon);
        assert!(act.mix_has_audio);
        assert!(act.monitor_has_audio);
        assert!(
            mix[0].abs() < 0.001,
            "first sample starts near 0: {}",
            mix[0]
        );
        assert!((mix[240 * 2] - 0.5).abs() < 1e-4, "settled after 5 ms");

        // Retrigger resets playhead smoothly via 5 ms crossfade without dropping or clicking.
        assert!(mixer.apply_control(SoundboardControl::Trigger {
            pad_id: InlinePadId::new("beep"),
            mode: SoundboardPlayMode::OneShot,
            cue_only: false,
            to_voice_mix: true,
            gain_lin: 1.0,
            fade_in_ms: DEFAULT_FADE_IN_MS,
            fade_out_ms: DEFAULT_FADE_OUT_MS,
            duration_ms: Some(1000),
            source: VoiceSource::Ram {
                samples: Arc::clone(&dc),
            },
        }));
        let _ = mixer.process(&mut mix, &mut mon);
        // Combined crossfade stays smooth near 0.5 without clipping or stepping to 0.
        for f in 0..480 {
            assert!(
                mix[f * 2] >= 0.48 && mix[f * 2] <= 0.52,
                "crossfade frame {f} out of smooth band: {}",
                mix[f * 2]
            );
        }

        // Stop triggers 150 ms fade-out = 7200 frames at 48 kHz.
        mixer.apply_control(SoundboardControl::Stop {
            pad_id: InlinePadId::new("beep"),
            fade_out_ms: None,
        });
        let mut fade_mix = vec![0.0f32; 8000 * 2];
        let mut fade_mon = vec![0.0f32; 8000 * 2];
        let act = mixer.process(&mut fade_mix, &mut fade_mon);
        assert_eq!(act.active_voices, 0, "voice retired after 150 ms fade-out");
        assert!(fade_mix[3600 * 2] > 0.1 && fade_mix[3600 * 2] < 0.4);
        assert_eq!(fade_mix[7500 * 2], 0.0);
    }

    #[test]
    fn voice_pool_enforces_max_16_voices_and_steals_oldest_smoothly() {
        let mut mixer = SoundboardMixer::new(SAMPLE_RATE);
        let clip: Arc<[f32]> = Arc::from(vec![0.05f32; 48_000 * 2]);

        for i in 0..16 {
            let id = format!("pad-{i}");
            mixer.apply_control(SoundboardControl::Trigger {
                pad_id: InlinePadId::new(&id),
                mode: SoundboardPlayMode::OneShot,
                cue_only: false,
                to_voice_mix: true,
                gain_lin: 1.0,
                fade_in_ms: 5,
                fade_out_ms: 150,
                duration_ms: Some(1000),
                source: VoiceSource::Ram {
                    samples: Arc::clone(&clip),
                },
            });
        }

        // Advance 10 ms so all 16 voices finish their 5 ms fade-in (env = 1.0).
        let mut mix = vec![0.0f32; 480 * 2];
        let mut mon = vec![0.0f32; 480 * 2];
        mixer.process(&mut mix, &mut mon);

        for i in 16..20 {
            let id = format!("pad-{i}");
            mixer.apply_control(SoundboardControl::Trigger {
                pad_id: InlinePadId::new(&id),
                mode: SoundboardPlayMode::OneShot,
                cue_only: false,
                to_voice_mix: true,
                gain_lin: 1.0,
                fade_in_ms: 5,
                fade_out_ms: 150,
                duration_ms: Some(1000),
                source: VoiceSource::Ram {
                    samples: Arc::clone(&clip),
                },
            });
        }

        assert_eq!(mixer.active_voice_count(), MAX_VOICES);
        assert_eq!(mixer.dying_voice_count(), 4);

        let mut reports = Vec::new();
        mixer.collect_active_reports(&mut reports);
        assert_eq!(reports.len(), MAX_VOICES);
        assert!(
            reports
                .iter()
                .all(|r| r.pad_id != "pad-0" && r.pad_id != "pad-3")
        );
        assert!(reports.iter().any(|r| r.pad_id == "pad-19"));

        // After 150 ms (7200+ frames), dying stolen tails finish and drop to 0.
        let mut mix = vec![0.0f32; 8000 * 2];
        let mut mon = vec![0.0f32; 8000 * 2];
        mixer.process(&mut mix, &mut mon);
        assert_eq!(mixer.dying_voice_count(), 0);
        assert_eq!(mixer.active_voice_count(), MAX_VOICES);
    }

    #[test]
    fn cue_only_voice_leaves_mix_out_exact_zero_while_playing_to_monitor() {
        let mut mixer = SoundboardMixer::new(SAMPLE_RATE);
        let clip: Arc<[f32]> = Arc::from(
            (0..2400)
                .flat_map(|n| {
                    let s = (0.3 * (TAU * 440.0 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32;
                    [s, -s]
                })
                .collect::<Vec<_>>(),
        );
        mixer.apply_control(SoundboardControl::Trigger {
            pad_id: InlinePadId::new("cue"),
            mode: SoundboardPlayMode::OneShot,
            cue_only: true,
            to_voice_mix: true,
            gain_lin: 1.0,
            fade_in_ms: 0,
            fade_out_ms: 150,
            duration_ms: Some(50),
            source: VoiceSource::Ram { samples: clip },
        });
        let mut mix = vec![0.0f32; 2400 * 2];
        let mut mon = vec![0.0f32; 2400 * 2];
        let act = mixer.process(&mut mix, &mut mon);
        assert!(!act.mix_has_audio);
        assert!(act.monitor_has_audio);
        assert!(mix.iter().all(|&s| s == 0.0));
        assert!(mon.iter().any(|&s| s.abs() > 0.1));
    }

    #[test]
    fn put_pad_adds_one_pad_and_leaves_the_loaded_ones() {
        let tmp = TmpDir::new("put-pad");
        let a = tmp.path().join("a.wav");
        let b = tmp.path().join("b.wav");
        let samples: Vec<f32> = (0..4_800)
            .map(|n| (0.25 * (TAU * 440.0 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32)
            .collect();
        write_test_wav(&a, SAMPLE_RATE, 1, &samples);
        write_test_wav(&b, SAMPLE_RATE, 1, &samples);
        let spec = |id: &str, path: std::path::PathBuf| PadAudioSpec {
            pad_id: id.into(),
            label: format!("Default: {id}"),
            path,
            mode: SoundboardPlayMode::OneShot,
            trim_start_ms: 0,
            trim_end_ms: None,
            fade_in_ms: 5,
            fade_out_ms: 150,
            gain_db: 0.0,
            cue_only: true,
            voice_mix: true,
        };
        let mut sb = EngineSoundboard::new();
        sb.load_bank("default".into(), vec![spec("a", a)], |_| true);
        sb.put_pad(spec("preview", b.clone()), |_| true);
        assert!(sb.pads.contains_key("a"), "the loaded pad stays");
        assert!(sb.pads.contains_key("preview"));
        let (_, marker) = sb.prepare_play("preview", Some(true), 0.0, None).unwrap();
        assert_eq!(
            marker, None,
            "a headphones-only preview never marks a recording"
        );
        // A file that cannot be read is reported, not added.
        let mut errors = 0;
        sb.put_pad(spec("bad", tmp.path().join("missing.wav")), |_| {
            errors += 1;
            true
        });
        assert_eq!(errors, 1);
        assert!(!sb.pads.contains_key("bad"));
        // Loading a bank drops it again.
        sb.load_bank("default".into(), vec![spec("b", b)], |_| true);
        assert!(!sb.pads.contains_key("preview"));
    }

    #[test]
    fn long_wav_over_30s_preloads_2s_head_and_streams_remainder_over_rtrb() {
        let tmp = TmpDir::new("stream-32s");
        let wav_path = tmp.path().join("long.wav");
        // 32 seconds mono 48 kHz sine (exceeds 30 s preload limit).
        let frames = SAMPLE_RATE as usize * 32;
        let samples: Vec<f32> = (0..frames)
            .map(|n| (0.25 * (TAU * 220.0 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32)
            .collect();
        write_test_wav(&wav_path, SAMPLE_RATE, 1, &samples);

        let mut sb = EngineSoundboard::new();
        sb.load_bank(
            "default".into(),
            vec![PadAudioSpec {
                pad_id: "long".into(),
                label: "Default: Long".into(),
                path: wav_path,
                mode: SoundboardPlayMode::OneShot,
                trim_start_ms: 0,
                trim_end_ms: None,
                fade_in_ms: 0,
                fade_out_ms: 150,
                gain_db: 0.0,
                cue_only: false,
                voice_mix: true,
            }],
            |_| true,
        );

        let loaded = sb.pads.get("long").expect("loaded pad");
        match &loaded.clip {
            PreparedClip::Stream {
                head, duration_ms, ..
            } => {
                assert_eq!(head.len(), STREAM_HEAD_FRAMES * 2);
                assert_eq!(*duration_ms, 32_000);
            }
            PreparedClip::Ram { .. } => panic!("expected > 30 s clip to use streaming"),
        }

        let (ctrl, marker) = sb.prepare_play("long", None, 0.0, None).unwrap();
        assert_eq!(marker.as_deref(), Some("Default: Long"));

        let mut mixer = sb.mixer_slot.lock().unwrap().take().unwrap();
        assert!(mixer.apply_control(ctrl));

        // Give the background reader thread a moment to populate the ringbuffer, then pull > 2.5 s
        // of stereo frames across the RAM-head -> rtrb-stream boundary!
        std::thread::sleep(Duration::from_millis(80));
        let mut mix = vec![0.0f32; (SAMPLE_RATE as usize / 2) * 2];
        let mut mon = vec![0.0f32; (SAMPLE_RATE as usize / 2) * 2];
        for half_sec in 0..6 {
            let act = mixer.process(&mut mix, &mut mon);
            assert!(act.mix_has_audio, "half_sec {half_sec} should have audio");
            let peak = mix.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
            assert!(
                peak > 0.2,
                "half_sec {half_sec} across head->stream transition had low peak {peak}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // Stop and verify `"nv-sb-stream"` exits cleanly!
        mixer.apply_control(SoundboardControl::StopAll { fade_out_ms: 0 });
        mixer.process(&mut mix[..128], &mut mon[..128]);
        *sb.mixer_slot.lock().unwrap() = Some(mixer);
        sb.shutdown();
    }

    #[test]
    fn stop_zero_fade_also_silences_dying_retrigger_tails_without_touching_other_pads() {
        let mut mixer = SoundboardMixer::new(SAMPLE_RATE);
        let tone_a: Arc<[f32]> = Arc::from(vec![0.5f32; 4800 * 2]);
        let tone_b: Arc<[f32]> = Arc::from(vec![0.25f32; 4800 * 2]);

        // Trigger pad A twice so the first instance moves to `dying`, plus pad B as bystander.
        for _ in 0..2 {
            mixer.apply_control(SoundboardControl::Trigger {
                pad_id: InlinePadId::new("a"),
                mode: SoundboardPlayMode::OneShot,
                cue_only: false,
                to_voice_mix: true,
                gain_lin: 1.0,
                fade_in_ms: 0,
                fade_out_ms: 150,
                duration_ms: Some(100),
                source: VoiceSource::Ram {
                    samples: Arc::clone(&tone_a),
                },
            });
        }
        mixer.apply_control(SoundboardControl::Trigger {
            pad_id: InlinePadId::new("b"),
            mode: SoundboardPlayMode::OneShot,
            cue_only: false,
            to_voice_mix: true,
            gain_lin: 1.0,
            fade_in_ms: 0,
            fade_out_ms: 150,
            duration_ms: Some(100),
            source: VoiceSource::Ram { samples: tone_b },
        });
        assert_eq!(mixer.active_voice_count(), 2);
        assert_eq!(mixer.dying_voice_count(), 1);

        // Hard-stop pad A: both active and dying slots for pad A must retire immediately,
        // leaving only pad B audible at 0.25.
        mixer.apply_control(SoundboardControl::Stop {
            pad_id: InlinePadId::new("a"),
            fade_out_ms: Some(0),
        });
        assert_eq!(mixer.active_voice_count(), 1);
        assert_eq!(mixer.dying_voice_count(), 0);

        let mut mix = vec![0.0f32; 128 * 2];
        let mut mon = vec![0.0f32; 128 * 2];
        let act = mixer.process(&mut mix, &mut mon);
        assert_eq!(act.active_voices, 1);
        assert!(mix.iter().all(|&s| (s - 0.25).abs() < 1e-4));
    }

    fn write_test_aiff_pcm16_mono(path: &Path, sample_rate: u32, samples: &[f32]) {
        // Big-endian AIFF so decoding goes through `load_symphonia_clip` + `stream_symphonia_pass`.
        let num_frames = samples.len() as u32;
        let ssnd_data_bytes = num_frames * 2;
        let ssnd_chunk_size = 8 + ssnd_data_bytes;
        let form_size = 4 + (8 + 18) + (8 + ssnd_chunk_size);

        let mut bytes = Vec::with_capacity(8 + form_size as usize);
        bytes.extend_from_slice(b"FORM");
        bytes.extend_from_slice(&form_size.to_be_bytes());
        bytes.extend_from_slice(b"AIFF");

        bytes.extend_from_slice(b"COMM");
        bytes.extend_from_slice(&18u32.to_be_bytes());
        bytes.extend_from_slice(&1u16.to_be_bytes()); // mono
        bytes.extend_from_slice(&num_frames.to_be_bytes());
        bytes.extend_from_slice(&16u16.to_be_bytes()); // 16-bit
        // 80-bit IEEE 754 extended float for 48_000 Hz: exp = 16398 (0x400E), mantissa = 0xBB80 << 48
        assert_eq!(sample_rate, 48_000);
        bytes.extend_from_slice(&0x400Eu16.to_be_bytes());
        bytes.extend_from_slice(&0xBB80_0000_0000_0000u64.to_be_bytes());

        bytes.extend_from_slice(b"SSND");
        bytes.extend_from_slice(&ssnd_chunk_size.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes()); // offset
        bytes.extend_from_slice(&0u32.to_be_bytes()); // block_size
        for &s in samples {
            let q = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            bytes.extend_from_slice(&q.to_be_bytes());
        }
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn long_symphonia_aiff_over_30s_seams_head_to_stream_without_dropped_frames() {
        let tmp = TmpDir::new("symphonia-seam");
        let aiff_path = tmp.path().join("long.aiff");
        // 32 s continuous 440 Hz sine (not divisible by power-of-2 Symphonia packet sizes at 2 s).
        let frames = SAMPLE_RATE as usize * 32;
        let samples: Vec<f32> = (0..frames)
            .map(|n| (0.4 * (TAU * 440.0 * n as f64 / f64::from(SAMPLE_RATE)).sin()) as f32)
            .collect();
        write_test_aiff_pcm16_mono(&aiff_path, SAMPLE_RATE, &samples);

        let mut sb = EngineSoundboard::new();
        sb.load_bank(
            "default".into(),
            vec![PadAudioSpec {
                pad_id: "long-aiff".into(),
                label: "Default: Long AIFF".into(),
                path: aiff_path,
                mode: SoundboardPlayMode::OneShot,
                trim_start_ms: 0,
                trim_end_ms: None,
                fade_in_ms: 0,
                fade_out_ms: 150,
                gain_db: 0.0,
                cue_only: false,
                voice_mix: true,
            }],
            |_| true,
        );

        let loaded = sb.pads.get("long-aiff").expect("loaded aiff pad");
        let head_frames = match &loaded.clip {
            PreparedClip::Stream { head, .. } => head.len() / 2,
            PreparedClip::Ram { .. } => panic!("expected > 30 s AIFF clip to use streaming"),
        };
        assert!(head_frames >= STREAM_HEAD_FRAMES);

        let (ctrl, _) = sb.prepare_play("long-aiff", None, 0.0, None).unwrap();
        let mut mixer = sb.mixer_slot.lock().unwrap().take().unwrap();
        assert!(mixer.apply_control(ctrl));

        std::thread::sleep(Duration::from_millis(100));
        // Read 2.5 s across the head -> stream boundary and verify phase continuity (max sample step).
        let total_check_frames = SAMPLE_RATE as usize * 5 / 2;
        let mut rendered = Vec::with_capacity(total_check_frames * 2);
        let mut mix = vec![0.0f32; 4096 * 2];
        let mut mon = vec![0.0f32; 4096 * 2];
        while rendered.len() / 2 < total_check_frames {
            let act = mixer.process(&mut mix, &mut mon);
            assert!(act.mix_has_audio);
            rendered.extend_from_slice(&mix);
            std::thread::sleep(Duration::from_millis(5));
        }

        // Max theoretical step per sample of 440 Hz sine at 48 kHz * 0.4 is ~0.0230; a dropped
        // packet at the seam causes a much larger jump.
        let seam_lo = head_frames.saturating_sub(2048);
        let seam_hi = (head_frames + 2048).min(rendered.len() / 2 - 1);
        let mut max_step = 0.0f32;
        for f in seam_lo..seam_hi {
            let step = (rendered[(f + 1) * 2] - rendered[f * 2]).abs();
            max_step = max_step.max(step);
        }
        assert!(
            max_step < 0.03,
            "expected phase-continuous Symphonia head->stream seam around frame {head_frames}, got max step {max_step}"
        );

        mixer.apply_control(SoundboardControl::StopAll { fade_out_ms: 0 });
        mixer.process(&mut mix[..128], &mut mon[..128]);
        *sb.mixer_slot.lock().unwrap() = Some(mixer);
        sb.shutdown();
    }
}
