//! Soundboard manager, persistence, RustGuard enforcement, D17.33 agent gate, and
//! playback-only lease lifecycle (`nv-daemon`, SB4).
//!
//! # Zero cost at idle (CONTRIBUTING.md)
//!
//! No threads or timers run when the Soundboard surface is closed and nothing is playing.
//! Opening the Soundboard tab or popped-out window (`SoundboardOpenSurface` /
//! `SoundboardLease`) acquires a playback-only engine lease (zero capture nodes). Closing all
//! surfaces schedules an on-demand timer (`"nv-sb-idle"`) that releases the playback lease
//! after [`SOUNDBOARD_IDLE_SHUTDOWN`] (5 s) unless a recording or playback voice is still
//! active. The timer exits immediately when cancelled or at service shutdown.

mod generate;
mod library;
mod voice_fx;

use crate::service::{ClientRole, Service, lock};
use nv_audio::proto::{
    ActivePadReport, Command as EngineCommand, PadAudioSpec, SoundboardPlayMode as AudioPlayMode,
};
use nv_ipc::{
    Event, Request, Response, SoundboardActivePad, SoundboardBank, SoundboardClipRef,
    SoundboardClipStorage, SoundboardLoudness, SoundboardLoudnessBasis, SoundboardPad,
    SoundboardPadTint, SoundboardPlayMode, SoundboardStatus, StudioCaller, StudioTransportState,
};
use nv_soundboard::{
    Bank, BankStore, BusSettings, ClipImportOptions, ClipRef, ClipStorage, DEFAULT_THUMB_POINTS,
    DecodeLimits, LoudnessBasis, LoudnessMetadata, MAX_BANKS, MAX_ID_LEN, MAX_MANUAL_GAIN_DB,
    MAX_PADS_PER_BANK, MIN_MANUAL_GAIN_DB, NormalizationConfig, Pad, PadTint, PlayMode,
    WaveformThumb, default_banks_dir, default_clips_dir, sanitize_id, validate_bank_set,
    validate_id, validate_name,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Idle duration after closing the Soundboard surface / finishing background playback before
/// releasing the playback-only audio engine lease (research 07 §4.2, SB4).
pub const SOUNDBOARD_IDLE_SHUTDOWN: Duration = Duration::from_secs(5);

/// Maximum clip file size an assistant may import or configure (50 MiB, research 07 §6.1).
pub const MAX_AGENT_CLIP_BYTES: u64 = 50 * 1024 * 1024;

/// Maximum soundboard pad starts per second allowed for an assistant (D17.33).
pub const MAX_AGENT_PLAYS_PER_SEC: usize = 2;

/// Maximum soundboard level updates per second allowed for an assistant (research 07 §6.1).
pub const MAX_AGENT_LEVEL_CALLS_PER_SEC: usize = 5;

/// Maximum per-call gain delta in dB allowed for an assistant (D6).
pub const MAX_AGENT_GAIN_STEP_DB: f32 = 6.0;

/// Minimum soundboard master bus gain in dB.
pub const MIN_BUS_GAIN_DB: f32 = -60.0;

/// Maximum soundboard master bus gain in dB.
pub const MAX_BUS_GAIN_DB: f32 = 12.0;

/// Default ducking attenuation in dB when bus ducking is enabled.
const SOUNDBOARD_DUCK_DB: f32 = -12.0;

/// Maximum soundboard undo steps retained in memory.
const MAX_SOUNDBOARD_UNDO: usize = 200;

#[derive(Clone, Debug)]
struct SoundboardUndoSnapshot {
    banks_before: Vec<Bank>,
    active_bank_id: Option<String>,
    unavailable_pads: HashMap<(String, String), String>,
    gain_db: f32,
    mute: bool,
    duck: bool,
    cue_only: bool,
    send_to_virtual_source: bool,
}

#[derive(Clone, Debug)]
struct SoundboardUndoStep {
    by: StudioCaller,
    banks_changed: bool,
    snapshot: SoundboardUndoSnapshot,
}

/// Directory and timing configuration for the daemon's soundboard manager.
#[derive(Clone, Debug)]
pub struct SoundboardConfig {
    /// Directory storing `<bank-id>/bank.toml` (`$XDG_CONFIG_HOME/norse-voice/soundboard/banks`).
    /// When `None`, banks are kept in memory (for isolated unit tests).
    pub banks_dir: Option<PathBuf>,
    /// Directory storing copied clips (`$XDG_DATA_HOME/norse-voice/soundboard/clips`).
    pub clips_dir: Option<PathBuf>,
    /// Idle shutdown delay after closing surfaces / stopping playback (default 5 s).
    pub idle_shutdown: Duration,
}

impl Default for SoundboardConfig {
    fn default() -> Self {
        Self {
            banks_dir: None,
            clips_dir: None,
            idle_shutdown: SOUNDBOARD_IDLE_SHUTDOWN,
        }
    }
}

impl SoundboardConfig {
    /// Resolves soundboard directories from XDG environment variables.
    pub fn from_env() -> Self {
        Self {
            banks_dir: default_banks_dir(),
            clips_dir: default_clips_dir(),
            idle_shutdown: SOUNDBOARD_IDLE_SHUTDOWN,
        }
    }
}

#[derive(Clone, Debug)]
struct ActivePadVoice {
    bank_id: String,
    pad_id: String,
    label: String,
    mode: PlayMode,
    cue_only: bool,
    started_at: Instant,
    duration_ms: Option<u64>,
    reported_position_ms: Option<u64>,
    engine_confirmed: bool,
    by: StudioCaller,
}

impl ActivePadVoice {
    fn finite_end(&self) -> Option<Instant> {
        match self.mode {
            PlayMode::OneShot => self
                .duration_ms
                .map(|ms| self.started_at + Duration::from_millis(ms)),
            PlayMode::Toggle | PlayMode::Hold | PlayMode::Loop => None,
        }
    }

    fn is_finished_at(&self, now: Instant) -> bool {
        self.finite_end().is_some_and(|end| now >= end)
    }

    fn to_ipc(&self, now: Instant) -> SoundboardActivePad {
        let elapsed_ms = self
            .reported_position_ms
            .unwrap_or_else(|| now.saturating_duration_since(self.started_at).as_millis() as u64);
        let (position_ms, remaining_ms) = match self.mode {
            PlayMode::Loop => {
                let pos = match self.duration_ms {
                    Some(d) if d > 0 => elapsed_ms % d,
                    _ => elapsed_ms,
                };
                (pos, None)
            }
            _ => {
                let rem = self.duration_ms.map(|d| d.saturating_sub(elapsed_ms));
                let pos = match self.duration_ms {
                    Some(d) => elapsed_ms.min(d),
                    None => elapsed_ms,
                };
                (pos, rem)
            }
        };
        SoundboardActivePad {
            bank_id: self.bank_id.clone(),
            pad_id: self.pad_id.clone(),
            label: self.label.clone(),
            cue_only: self.cue_only,
            position_ms,
            duration_ms: self.duration_ms,
            remaining_ms,
            by: self.by,
        }
    }
}

type WaveformKey = (PathBuf, Option<String>);
type WaveformBins = Vec<(f32, f32)>;

struct SoundboardState {
    config: SoundboardConfig,
    memory_banks: Vec<Bank>,
    active_bank_id: Option<String>,
    engine_loaded_bank: Option<(String, u64)>,
    gain_db: f32,
    mute: bool,
    duck: bool,
    cue_only: bool,
    send_to_virtual_source: bool,
    external_virtual_source_active: bool,
    allow_agent_soundboard: bool,
    /// Open surfaces with how many connections hold each (two clients may open the same name).
    open_surfaces: HashMap<String, u32>,
    lease_active: bool,
    active_pads: Vec<ActivePadVoice>,
    /// Voice effects are switched on (D17.58). Off: a voice effect pad stays in its bank, is
    /// shown as unavailable and does nothing.
    voice_fx: bool,
    /// Voice effect pads whose effect is on now (VX8; not sound voices).
    fx_voices: Vec<voice_fx::FxVoice>,
    /// Voice effect pads held down, with what their channels had before (VX8).
    fx_holds: Vec<voice_fx::FxHold>,
    unavailable_pads: HashMap<(String, String), String>,
    waveform_cache: HashMap<WaveformKey, WaveformBins>,
    agent_play_times: VecDeque<Instant>,
    agent_level_times: VecDeque<Instant>,
    undo_stack: Vec<SoundboardUndoStep>,
    idle_deadline: Option<Instant>,
    idle_thread: Option<JoinHandle<()>>,
    shutting_down: bool,
}

impl SoundboardState {
    fn new(config: SoundboardConfig) -> Self {
        Self {
            config,
            memory_banks: vec![Bank::empty_default()],
            active_bank_id: None,
            engine_loaded_bank: None,
            gain_db: 0.0,
            mute: false,
            duck: false,
            cue_only: false,
            send_to_virtual_source: false,
            external_virtual_source_active: false,
            allow_agent_soundboard: false,
            open_surfaces: HashMap::new(),
            lease_active: false,
            active_pads: Vec::new(),
            voice_fx: false,
            fx_voices: Vec::new(),
            fx_holds: Vec::new(),
            unavailable_pads: HashMap::new(),
            waveform_cache: HashMap::new(),
            agent_play_times: VecDeque::new(),
            agent_level_times: VecDeque::new(),
            undo_stack: Vec::new(),
            idle_deadline: None,
            idle_thread: None,
            shutting_down: false,
        }
    }

    fn virtual_source_active(&self) -> bool {
        self.send_to_virtual_source || self.external_virtual_source_active
    }

    /// One more connection holds `surface` open.
    fn surface_opened(&mut self, surface: &str) {
        *self.open_surfaces.entry(surface.to_owned()).or_insert(0) += 1;
    }

    /// One connection let go of `surface`; the name goes away when nobody holds it.
    fn surface_closed(&mut self, surface: &str) {
        if let Some(n) = self.open_surfaces.get_mut(surface) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.open_surfaces.remove(surface);
            }
        }
    }

    /// Voices that never end by themselves (Loop, Toggle, Hold) and still run.
    fn endless_voice_ids(&self, now: Instant) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for v in &self.active_pads {
            if v.finite_end().is_none() && !v.is_finished_at(now) && !ids.contains(&v.pad_id) {
                ids.push(v.pad_id.clone());
            }
        }
        ids
    }

    fn prune_finished_voices(&mut self, now: Instant) {
        self.active_pads.retain(|v| !v.is_finished_at(now));
    }

    fn take_finished_voices(&mut self, now: Instant) -> Vec<(String, String)> {
        let mut finished = Vec::new();
        let mut retained = Vec::with_capacity(self.active_pads.len());
        for v in self.active_pads.drain(..) {
            if v.is_finished_at(now) {
                finished.push((v.bank_id, v.pad_id));
            } else {
                retained.push(v);
            }
        }
        self.active_pads = retained;
        finished
    }

    fn next_voice_end(&self, now: Instant) -> Option<Instant> {
        self.active_pads
            .iter()
            .filter(|v| !v.is_finished_at(now))
            .filter_map(ActivePadVoice::finite_end)
            .min()
    }

    fn has_running_voices(&self, now: Instant) -> bool {
        self.active_pads.iter().any(|v| !v.is_finished_at(now))
    }

    fn compute_idle_deadline(&self, now: Instant) -> Option<Instant> {
        if self.shutting_down || !self.lease_active || !self.open_surfaces.is_empty() {
            return None;
        }
        let mut latest_end = now;
        for v in &self.active_pads {
            if v.is_finished_at(now) {
                continue;
            }
            match v.finite_end() {
                Some(end) if end > latest_end => latest_end = end,
                Some(_) => {}
                // Infinite/sustained mode (Toggle, Hold, Loop) keeps lease alive until stopped.
                None => return None,
            }
        }
        Some(latest_end + self.config.idle_shutdown)
    }

    /// True when any bank has a pad that is not the built-in test tone. Reads the banks without
    /// creating the default board.
    fn has_own_pads(&self) -> bool {
        let banks = match &self.config.banks_dir {
            Some(dir) => BankStore::new(dir).list().unwrap_or_default(),
            None => self.memory_banks.clone(),
        };
        banks
            .iter()
            .flat_map(|b| b.pads.iter())
            .any(|p| p.id != nv_soundboard::TEST_TONE_PAD_ID)
    }

    /// Where the bus settings (level, Mute, Duck) are kept: next to the banks folder.
    fn bus_path(&self) -> Option<PathBuf> {
        self.config
            .banks_dir
            .as_deref()
            .and_then(Path::parent)
            .map(|p| p.join(nv_soundboard::BUS_FILE_NAME))
    }

    /// Saves level, Mute and Duck. An error text when it could not be written.
    fn save_bus(&self) -> Result<(), String> {
        let Some(path) = self.bus_path() else {
            return Ok(());
        };
        BusSettings {
            gain_db: self.gain_db,
            mute: self.mute,
            duck: self.duck,
        }
        .save(&path)
        .map_err(|e| e.to_string())
    }

    /// True when the clip file of `pad` is not there.
    fn clip_file_missing(&self, pad: &Pad) -> bool {
        !pad.is_voice_fx()
            && resolve_clip_path(&pad.clip, self.config.clips_dir.as_deref())
                .is_ok_and(|p| fs::metadata(&p).is_err())
    }

    fn load_banks(&self) -> Result<Vec<Bank>, String> {
        match &self.config.banks_dir {
            Some(dir) => {
                let mut banks = BankStore::new(dir).list().map_err(|e| e.to_string())?;
                if banks.is_empty() {
                    if let Some(clips_dir) = &self.config.clips_dir {
                        let bank =
                            nv_soundboard::create_default_board_with_test_tone(dir, clips_dir)
                                .map_err(|e| e.to_string())?;
                        banks.push(bank);
                    } else {
                        banks.push(Bank::empty_default());
                    }
                }
                Ok(banks)
            }
            None => Ok(self.memory_banks.clone()),
        }
    }

    fn save_bank(&mut self, bank: &Bank) -> Result<(), String> {
        bank.validate().map_err(|e| e.to_string())?;
        match &self.config.banks_dir {
            Some(dir) => {
                BankStore::new(dir).save(bank).map_err(|e| e.to_string())?;
                Ok(())
            }
            None => {
                let mut next = self.memory_banks.clone();
                if let Some(existing) = next.iter_mut().find(|b| b.id == bank.id) {
                    *existing = bank.clone();
                } else {
                    next.push(bank.clone());
                }
                next.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.id.cmp(&b.id)));
                validate_bank_set(&next).map_err(|e| e.to_string())?;
                self.memory_banks = next;
                Ok(())
            }
        }
    }

    fn delete_bank(&mut self, bank_id: &str) -> Result<(), String> {
        validate_id("bank", bank_id).map_err(|e| e.to_string())?;
        match &self.config.banks_dir {
            Some(dir) => {
                let deleted = BankStore::new(dir)
                    .delete(bank_id)
                    .map_err(|e| e.to_string())?;
                if !deleted {
                    return Err(format!("Soundboard bank {bank_id:?} was not found."));
                }
            }
            None => {
                let Some(pos) = self.memory_banks.iter().position(|b| b.id == bank_id) else {
                    return Err(format!("Soundboard bank {bank_id:?} was not found."));
                };
                self.memory_banks.remove(pos);
            }
        }
        self.active_pads.retain(|v| v.bank_id != bank_id);
        self.fx_voices.retain(|v| v.bank_id != bank_id);
        self.fx_holds.retain(|h| h.bank_id != bank_id);
        self.unavailable_pads.retain(|(b, _), _| b != bank_id);
        if self.active_bank_id.as_deref() == Some(bank_id) {
            self.active_bank_id = None;
        }
        if self
            .engine_loaded_bank
            .as_ref()
            .is_some_and(|(b, _)| b == bank_id)
        {
            self.engine_loaded_bank = None;
        }
        Ok(())
    }

    fn status_snapshot(
        &self,
        available: bool,
        reason: Option<String>,
        recording_soundboard: bool,
        now: Instant,
    ) -> SoundboardStatus {
        let active_pads = self
            .active_pads
            .iter()
            .filter(|v| !v.is_finished_at(now) && v.pad_id != generate::PREVIEW_PAD_ID)
            .map(|v| v.to_ipc(now))
            .chain(self.fx_voices.iter().map(voice_fx::FxVoice::to_ipc))
            .collect();
        SoundboardStatus {
            gain_db: self.gain_db,
            mute: self.mute,
            duck: self.duck,
            cue_only: self.cue_only,
            send_to_virtual_source: self.send_to_virtual_source,
            virtual_source_active: self.virtual_source_active(),
            allow_agent_soundboard: self.allow_agent_soundboard,
            surface_open: !self.open_surfaces.is_empty(),
            lease_active: self.lease_active,
            recording_soundboard,
            available,
            reason,
            active_bank_id: self.active_bank_id.clone(),
            active_pads,
        }
    }

    fn waveform_for(&mut self, pad: &Pad) -> Vec<(f32, f32)> {
        if pad.is_voice_fx() {
            return Vec::new();
        }
        let Ok(path) = resolve_clip_path(&pad.clip, self.config.clips_dir.as_deref()) else {
            return Vec::new();
        };
        let key = (path.clone(), pad.clip.sha256.clone());
        if let Some(cached) = self.waveform_cache.get(&key) {
            return cached.clone();
        }
        let wf = match WaveformThumb::from_file(&path, DEFAULT_THUMB_POINTS) {
            Ok(thumb) => thumb.bins.into_iter().map(|b| (b.min, b.max)).collect(),
            Err(_) => Vec::new(),
        };
        self.waveform_cache.insert(key, wf.clone());
        wf
    }

    fn build_ipc_pad(&mut self, pad: &Pad, bank_id: &str, now: Instant) -> SoundboardPad {
        let waveform = self.waveform_for(pad);
        let mut ipc = pad_to_ipc(
            pad,
            bank_id,
            &self.active_pads,
            &self.unavailable_pads,
            waveform,
            now,
        );
        voice_fx::mark_playing(&mut ipc, self, bank_id);
        if ipc.voice_fx.is_some() && !self.voice_fx {
            ipc.unavailable_reason = Some(nv_ipc::VOICE_FX_PAD_OFF.to_owned());
        }
        // A pad whose file is gone must not look normal (F48).
        if ipc.unavailable_reason.is_none() && self.clip_file_missing(pad) {
            ipc.unavailable_reason = Some(format!(
                "The sound file for {:?} is missing. Add the sound again or clear the pad.",
                pad.label
            ));
        }
        ipc
    }

    fn build_ipc_bank(&mut self, bank: &Bank, now: Instant) -> SoundboardBank {
        let pads = bank
            .pads
            .iter()
            .map(|p| self.build_ipc_pad(p, &bank.id, now))
            .collect();
        SoundboardBank {
            id: bank.id.clone(),
            name: bank.name.clone(),
            index: bank.index,
            pads,
        }
    }

    fn build_ipc_banks(&mut self, banks: &[Bank], now: Instant) -> Vec<SoundboardBank> {
        banks.iter().map(|b| self.build_ipc_bank(b, now)).collect()
    }

    fn capture_undo_snapshot(&self, banks_before: Vec<Bank>) -> SoundboardUndoSnapshot {
        SoundboardUndoSnapshot {
            banks_before,
            active_bank_id: self.active_bank_id.clone(),
            unavailable_pads: self.unavailable_pads.clone(),
            gain_db: self.gain_db,
            mute: self.mute,
            duck: self.duck,
            cue_only: self.cue_only,
            send_to_virtual_source: self.send_to_virtual_source,
        }
    }

    fn push_undo(&mut self, step: SoundboardUndoStep) {
        if self.undo_stack.len() >= MAX_SOUNDBOARD_UNDO {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(step);
    }

    fn restore_banks(&mut self, banks: Vec<Bank>) -> Result<(), String> {
        match &self.config.banks_dir {
            Some(dir) => {
                let store = BankStore::new(dir);
                let current = store.list().map_err(|e| e.to_string())?;
                let keep_ids: HashSet<&str> = banks.iter().map(|b| b.id.as_str()).collect();
                for cur in &current {
                    if !keep_ids.contains(cur.id.as_str()) {
                        let _ = store.delete(&cur.id).map_err(|e| e.to_string())?;
                    }
                }
                for bank in &banks {
                    store.save(bank).map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            None => {
                let mut next = banks;
                next.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.id.cmp(&b.id)));
                validate_bank_set(&next).map_err(|e| e.to_string())?;
                self.memory_banks = next;
                Ok(())
            }
        }
    }
}

/// Service-owned soundboard manager (`nv-daemon`, SB4).
pub struct Soundboard {
    state: Mutex<SoundboardState>,
    timer_cv: Condvar,
}

impl Soundboard {
    /// Creates a new soundboard manager with `config`. Starts zero background threads or timers.
    pub fn new(config: SoundboardConfig) -> Self {
        Self {
            state: Mutex::new(SoundboardState::new(config)),
            timer_cv: Condvar::new(),
        }
    }

    /// Whether voice effects are switched on (D17.58), set once as the service starts.
    pub(crate) fn set_voice_fx(&self, on: bool) {
        lock(&self.state).voice_fx = on;
    }

    pub(crate) fn shutdown(&self) {
        let thread = {
            let mut st = lock(&self.state);
            st.shutting_down = true;
            st.idle_deadline = None;
            self.timer_cv.notify_all();
            st.idle_thread.take()
        };
        if let Some(h) = thread {
            let _ = h.join();
        }
    }
}

impl Drop for Soundboard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Service {
    /// Updates soundboard directory/timer configuration (intended for daemon startup or tests).
    pub fn configure_soundboard(&self, config: SoundboardConfig) {
        let mut st = lock(&self.soundboard().state);
        st.config = config;
        // Level, Mute and Duck come back after a restart (decision 8). The assistant switch never
        // does: it always starts off.
        if let Some(path) = st.bus_path() {
            match BusSettings::load(&path) {
                Ok(b) if (MIN_BUS_GAIN_DB..=MAX_BUS_GAIN_DB).contains(&b.gain_db) => {
                    st.gain_db = b.gain_db;
                    st.mute = b.mute;
                    st.duck = b.duck;
                }
                Ok(_) => {}
                Err(e) => self.guard().warn(
                    "soundboard.bus-load",
                    format!("Could not read the saved soundboard levels: {e}"),
                ),
            }
        }
    }

    /// Sets whether an external virtual source (`Norse Voice Mix`, D17.7) is currently active.
    pub fn set_virtual_source_active(&self, active: bool) {
        {
            let mut st = lock(&self.soundboard().state);
            st.external_virtual_source_active = active;
        }
        let status = self.soundboard_status_snapshot();
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status),
        });
    }

    /// Stops any active soundboard idle timer and releases any playback lease (at shutdown).
    pub fn stop_soundboard(&self) {
        let (thread, had_lease) = {
            let sb = self.soundboard();
            let mut st = lock(&sb.state);
            st.shutting_down = true;
            st.idle_deadline = None;
            st.open_surfaces.clear();
            st.active_pads.clear();
            st.engine_loaded_bank = None;
            let had_lease = st.lease_active;
            st.lease_active = false;
            sb.timer_cv.notify_all();
            (st.idle_thread.take(), had_lease)
        };
        if let Some(h) = thread {
            let _ = h.join();
        }
        if had_lease {
            let _ = self.sb_command(&EngineCommand::SoundboardClose);
            self.release_playback_lease();
        }
    }

    /// True when the soundboard should have its own `Soundboard.wav` recording track (D17.33).
    ///
    /// Decided when the recording starts, and not by whether the Soundboard tab is open: the usual
    /// way to work is to press Record in the studio and trigger pads from keys, the CLI, or the
    /// assistant afterwards (F1, decision 27). So the track is there when the soundboard is in
    /// use: a surface or lease is open, a pad plays, or the person has put at least one sound of
    /// their own on a board. A fresh board that only has the test tone does not count.
    pub(crate) fn is_soundboard_active_for_recording(&self) -> bool {
        if self.sentinel().check_soundboard().is_err() {
            return false;
        }
        let st = lock(&self.soundboard().state);
        if st.lease_active || !st.open_surfaces.is_empty() || !st.active_pads.is_empty() {
            return true;
        }
        st.has_own_pads()
    }

    /// Pushes soundboard mix parameters and the active/target bank to `norse-voice-engine`.
    pub(crate) fn sync_soundboard_to_engine(&self, target_bank_id: Option<&str>) {
        let Some(engine_gen) = self.engine_generation() else {
            return;
        };
        let payload = {
            let mut st = lock(&self.soundboard().state);
            let Ok(banks) = st.load_banks() else {
                return;
            };
            let chosen_id = target_bank_id
                .map(str::to_owned)
                .or_else(|| st.active_bank_id.clone())
                .or_else(|| banks.first().map(|b| b.id.clone()));
            let Some(chosen_id) = chosen_id else {
                return;
            };
            let Some(bank) = banks.iter().find(|b| b.id == chosen_id) else {
                return;
            };
            let specs = build_engine_bank_specs(bank, st.config.clips_dir.as_deref());
            st.engine_loaded_bank = Some((bank.id.clone(), engine_gen));
            (
                bank.id.clone(),
                specs,
                st.gain_db,
                st.mute,
                if st.duck { SOUNDBOARD_DUCK_DB } else { 0.0 },
            )
        };
        let (bank_id, pads, gain_db, mute, duck_db) = payload;
        let _ = self.sb_command(&EngineCommand::SoundboardSetMix {
            gain_db,
            mute,
            duck_db,
        });
        let _ = self.sb_command(&EngineCommand::SoundboardLoadBank { bank_id, pads });
    }

    /// Sends one soundboard command to the engine. A failure is logged (not silently dropped)
    /// and handed back, so the caller can tell the person when it matters (F48).
    pub(crate) fn sb_command(&self, cmd: &EngineCommand) -> Result<(), String> {
        let result = self.send_engine_command(cmd);
        if let Err(why) = &result {
            self.guard().warn(
                "soundboard.engine-command",
                format!("A soundboard command did not reach the audio engine: {why}"),
            );
        }
        result
    }

    /// Broadcasts the current [`SoundboardStatus`] to connected IPC clients.
    pub(crate) fn broadcast_soundboard_state(&self) {
        let status = self.soundboard_status_snapshot();
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status),
        });
    }

    /// Handles [`nv_audio::proto::Report::SoundboardState`] from `norse-voice-engine`.
    pub(crate) fn on_engine_soundboard_state(
        &self,
        bank_id: Option<String>,
        active: Vec<ActivePadReport>,
    ) {
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (finished, status) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            let banks = st.load_banks().unwrap_or_default();
            let fallback_bank_id = bank_id
                .clone()
                .or_else(|| st.active_bank_id.clone())
                .or_else(|| banks.first().map(|b| b.id.clone()));

            let active_ids: HashSet<&str> = active.iter().map(|a| a.pad_id.as_str()).collect();
            let mut finished = Vec::new();
            let mut retained = Vec::with_capacity(st.active_pads.len());
            for v in st.active_pads.drain(..) {
                if active_ids.contains(v.pad_id.as_str())
                    || (!v.engine_confirmed
                        && now.duration_since(v.started_at) < Duration::from_millis(250)
                        && !v.is_finished_at(now))
                {
                    retained.push(v);
                } else {
                    finished.push((v.bank_id, v.pad_id));
                }
            }
            st.active_pads = retained;

            for rep in active {
                if let Some(existing) = st.active_pads.iter_mut().find(|v| v.pad_id == rep.pad_id) {
                    existing.engine_confirmed = true;
                    existing.reported_position_ms = Some(rep.position_ms);
                    if rep.duration_ms.is_some() {
                        existing.duration_ms = rep.duration_ms;
                    }
                    existing.cue_only = rep.cue_only;
                } else if let Some(ref b_id) = fallback_bank_id {
                    let pad = banks
                        .iter()
                        .find(|b| b.id == *b_id)
                        .and_then(|b| b.pads.iter().find(|p| p.id == rep.pad_id));
                    st.active_pads.push(ActivePadVoice {
                        bank_id: b_id.clone(),
                        pad_id: rep.pad_id.clone(),
                        label: pad.map_or_else(|| rep.pad_id.clone(), |p| p.label.clone()),
                        mode: pad.map_or(PlayMode::OneShot, |p| p.mode),
                        cue_only: rep.cue_only,
                        started_at: now,
                        duration_ms: rep.duration_ms,
                        reported_position_ms: Some(rep.position_ms),
                        engine_confirmed: true,
                        by: StudioCaller::User,
                    });
                }
            }

            (
                finished,
                st.status_snapshot(available, reason, recording_soundboard, now),
            )
        };
        self.sync_soundboard_idle_timer();
        for (bank_id, pad_id) in finished {
            if pad_id == generate::PREVIEW_PAD_ID {
                continue;
            }
            self.broadcast(&Event::SoundboardPadFinished {
                bank_id,
                pad_id,
                status: Box::new(status.clone()),
            });
        }
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status),
        });
    }

    /// Handles [`nv_audio::proto::Report::SoundboardPadEnded`] from `norse-voice-engine`.
    pub(crate) fn on_engine_soundboard_pad_ended(&self, bank_id: Option<String>, pad_id: String) {
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (resolved_bank_id, status) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            let mut matched_bank = bank_id.clone();
            let mut retained = Vec::with_capacity(st.active_pads.len());
            for v in st.active_pads.drain(..) {
                let matches_pad =
                    v.pad_id == pad_id && bank_id.as_deref().is_none_or(|b| b == v.bank_id);
                if matches_pad {
                    if matched_bank.is_none() {
                        matched_bank = Some(v.bank_id);
                    }
                } else if !v.is_finished_at(now) {
                    retained.push(v);
                }
            }
            st.active_pads = retained;
            let resolved_bank = matched_bank
                .or_else(|| st.active_bank_id.clone())
                .unwrap_or_else(|| "default".to_owned());
            (
                resolved_bank,
                st.status_snapshot(available, reason, recording_soundboard, now),
            )
        };
        self.sync_soundboard_idle_timer();
        // A preview of a generated sound is no pad of any bank.
        if pad_id != generate::PREVIEW_PAD_ID {
            self.broadcast(&Event::SoundboardPadFinished {
                bank_id: resolved_bank_id,
                pad_id,
                status: Box::new(status.clone()),
            });
        }
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status),
        });
    }

    /// Handles [`nv_audio::proto::Report::SoundboardError`] from `norse-voice-engine`.
    pub(crate) fn on_engine_soundboard_error(&self, pad_id: Option<String>, message: String) {
        self.guard().warn("soundboard.engine-error", &message);
        // A pad whose file is missing is that pad's problem and does not count towards switching
        // the whole soundboard off (F39); any other engine fault does.
        // `None`: the message is not about a pad of the active bank.
        let file_missing = pad_id.as_deref().and_then(|pid| {
            let st = lock(&self.soundboard().state);
            let banks = st.load_banks().unwrap_or_default();
            let bank_id = st
                .active_bank_id
                .clone()
                .or_else(|| banks.first().map(|b| b.id.clone()));
            banks
                .iter()
                .find(|b| Some(&b.id) == bank_id.as_ref())
                .and_then(|b| b.pads.iter().find(|p| p.id == pid))
                .map(|p| st.clip_file_missing(p))
        });
        // The engine loads pads on its own time, so "file not found" can arrive after the file is
        // back. Then it is old news: it must not mark the pad or count as a fault.
        if file_missing == Some(false) && message.ends_with(": file not found") {
            return;
        }
        let pad_file_missing = file_missing == Some(true);
        if !pad_file_missing {
            let _still_enabled = self.sentinel().soundboard_failed(&message);
        }
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (ipc_banks, status, has_pad) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            let banks = st.load_banks().unwrap_or_default();
            let target_bank_id = st
                .active_bank_id
                .clone()
                .or_else(|| banks.first().map(|b| b.id.clone()));
            let has_pad = if let (Some(b_id), Some(pid)) = (target_bank_id, pad_id.as_ref()) {
                st.unavailable_pads
                    .insert((b_id.clone(), pid.clone()), message.clone());
                st.active_pads
                    .retain(|v| !(v.bank_id == b_id && v.pad_id == *pid));
                true
            } else {
                if pad_id.is_none() {
                    st.active_pads.clear();
                }
                false
            };
            let ipc_banks = st.build_ipc_banks(&banks, now);
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (ipc_banks, status, has_pad)
        };
        self.sync_soundboard_idle_timer();
        if has_pad {
            self.broadcast(&Event::SoundboardChanged {
                banks: ipc_banks,
                status: Box::new(status.clone()),
            });
        }
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status),
        });
    }

    /// Returns a current [`SoundboardStatus`] snapshot without mutating state.
    pub fn soundboard_status_snapshot(&self) -> SoundboardStatus {
        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let mut st = lock(&self.soundboard().state);
        let now = Instant::now();
        st.prune_finished_voices(now);
        st.status_snapshot(available, reason, recording_soundboard, now)
    }

    /// True if a studio recording or count-in/pause is currently active.
    fn is_recording_active(&self) -> bool {
        if self.recording_active() {
            return true;
        }
        matches!(
            self.handle_studio_for_client(Request::StudioStatus, ClientRole::App),
            Response::StudioStatus { status }
                if matches!(
                    status.state,
                    StudioTransportState::Recording
                        | StudioTransportState::CountIn
                        | StudioTransportState::Paused
                )
        )
    }

    /// The assistant's changes to the board (import, clip info) are held back while recording or
    /// streaming to the virtual source, as for levels and undo, unless the person allowed the
    /// assistant to use the soundboard. Returns the refusal, or `None` when the change may go on.
    pub(super) fn agent_board_edit_refusal(
        &self,
        by: StudioCaller,
        what: &str,
    ) -> Option<Response> {
        if by != StudioCaller::Agent {
            return None;
        }
        let recording = self.is_recording_active();
        let st = lock(&self.soundboard().state);
        if !st.allow_agent_soundboard && (recording || st.virtual_source_active()) {
            return Some(err(format!(
                "{what} while recording or streaming requires enabling 'Allow the assistant to \
                 trigger soundboard clips' in Norse Voice."
            )));
        }
        None
    }

    fn ensure_soundboard_pipewire_probed(&self) {
        if !self.engine_running() {
            self.probe_pipewire();
        }
    }

    /// Imports a clip like [`prepare_imported_clip`] and also draws its waveform thumbnail, all
    /// before the soundboard lock is taken (F9): a long clip must not hold up Status, Play or
    /// Stop all while its thumbnail is drawn for the pad list.
    pub(super) fn prepare_clip(
        &self,
        source: &Path,
        clips_dir: Option<&Path>,
        link_only: bool,
        by: StudioCaller,
    ) -> Result<(ClipRef, LoudnessMetadata), String> {
        let res = prepare_imported_clip(source, clips_dir, link_only, by)?;
        self.warm_waveform(&res.0, clips_dir);
        Ok(res)
    }

    /// Draws a clip's waveform thumbnail outside the soundboard lock and caches it.
    fn warm_waveform(&self, clip: &ClipRef, clips_dir: Option<&Path>) {
        let Ok(path) = resolve_clip_path(clip, clips_dir) else {
            return;
        };
        let key = (path.clone(), clip.sha256.clone());
        if lock(&self.soundboard().state)
            .waveform_cache
            .contains_key(&key)
        {
            return;
        }
        let wf: WaveformBins = match WaveformThumb::from_file(&path, DEFAULT_THUMB_POINTS) {
            Ok(thumb) => thumb.bins.into_iter().map(|b| (b.min, b.max)).collect(),
            Err(_) => return,
        };
        lock(&self.soundboard().state)
            .waveform_cache
            .insert(key, wf);
    }

    fn soundboard_guard_status(&self) -> (bool, Option<String>) {
        match self.sentinel().check_soundboard() {
            Ok(()) => (true, None),
            Err(why) => (false, Some(why)),
        }
    }

    fn sync_soundboard_idle_timer(&self) {
        let old_finished = {
            let sb = self.soundboard();
            let mut st = lock(&sb.state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let next_deadline = st.compute_idle_deadline(now);
            let next_voice_end = st.next_voice_end(now);
            st.idle_deadline = next_deadline;
            sb.timer_cv.notify_all();

            if next_deadline.is_some() || next_voice_end.is_some() {
                let need_spawn = st.idle_thread.as_ref().is_none_or(JoinHandle::is_finished);
                if need_spawn {
                    let old = st.idle_thread.take();
                    let weak = self.me();
                    match std::thread::Builder::new()
                        .name("nv-sb-idle".into())
                        .spawn(move || run_soundboard_idle_timer(weak))
                    {
                        Ok(h) => st.idle_thread = Some(h),
                        Err(e) => {
                            self.guard().warn(
                                "soundboard.idle-timer",
                                format!("Could not start soundboard idle shutdown timer: {e}"),
                            );
                        }
                    }
                    old
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(old) = old_finished {
            let _ = old.join();
        }
    }

    /// Dispatches one soundboard IPC v4 request after role enforcement.
    pub(crate) fn handle_soundboard_for_client(&self, req: Request, role: ClientRole) -> Response {
        match req {
            Request::SoundboardList { bank_id } => self.soundboard_list(bank_id.as_deref()),
            Request::SoundboardCreateBank { name, id, by } => {
                self.soundboard_create_bank(&name, id.as_deref(), by)
            }
            Request::SoundboardRenameBank { bank_id, name } => {
                self.soundboard_rename_bank(&bank_id, &name)
            }
            Request::SoundboardDeleteBank { bank_id } => self.soundboard_delete_bank(&bank_id),
            Request::SoundboardSelectBank { bank_id } => self.soundboard_select_bank(&bank_id),
            Request::SoundboardUndo { by } => self.soundboard_undo(by),
            Request::SoundboardConfigurePad {
                bank_id,
                pad_id,
                slot,
                label,
                tint,
                mode,
                trim_start_ms,
                trim_end_ms,
                fade_in_ms,
                fade_out_ms,
                normalize,
                gain_db,
                send_to_virtual_source,
                cue_only,
                audio_path,
                link_only,
                by,
            } => self.soundboard_configure_pad(ConfigurePadParams {
                bank_id,
                pad_id,
                slot,
                label,
                tint,
                mode,
                trim_start_ms,
                trim_end_ms,
                fade_in_ms,
                fade_out_ms,
                normalize,
                gain_db,
                send_to_virtual_source,
                cue_only,
                audio_path,
                link_only,
                by,
            }),
            Request::SoundboardImportClip {
                bank_id,
                source_path,
                pad_id,
                slot,
                label,
                link_only,
                normalize,
                by,
            } => self.soundboard_import_clip(
                &bank_id,
                &source_path,
                pad_id.as_deref(),
                slot,
                label.as_deref(),
                link_only,
                normalize.unwrap_or(true),
                by,
            ),
            Request::SoundboardPutLibraryClip {
                sha256,
                bank_id,
                slot,
                by,
            } => self.soundboard_put_library_clip(&sha256, bank_id.as_deref(), slot, by),
            Request::SoundboardRecipes => self.soundboard_recipes(),
            Request::SoundboardGenerateSound {
                recipe,
                params,
                bank_id,
                slot,
                library_only,
                by,
            } => self.soundboard_generate_sound(
                &recipe,
                &params,
                bank_id.as_deref(),
                slot,
                library_only,
                by,
            ),
            Request::SoundboardPreviewSound { recipe, params } => {
                self.soundboard_preview_sound(&recipe, &params)
            }
            Request::SoundboardClearPad {
                bank_id,
                pad_id,
                by,
            } => self.soundboard_clear_pad(&bank_id, &pad_id, by),
            Request::SoundboardConfigureVoiceFx {
                bank_id,
                pad_id,
                slot,
                label,
                tint,
                mode,
                voice_fx,
                by,
            } => self.soundboard_configure_voice_fx(voice_fx::ConfigureFx {
                bank_id,
                pad_id,
                slot,
                label,
                tint,
                mode,
                voice_fx,
                by,
            }),
            Request::SoundboardPlay {
                bank_id,
                pad_id,
                cue_only,
                by,
            } => self.soundboard_play(bank_id.as_deref(), &pad_id, cue_only, by),
            Request::SoundboardStop {
                pad_id,
                fade_ms,
                by,
            } => self.soundboard_stop(&pad_id, fade_ms, by),
            Request::SoundboardStopAll { fade_ms, by } => self.soundboard_stop_all(fade_ms, by),
            Request::SoundboardSetLevel {
                gain_db,
                mute,
                duck,
                cue_only,
                send_to_virtual_source,
            } => self.soundboard_set_level(
                gain_db,
                mute,
                duck,
                cue_only,
                send_to_virtual_source,
                role,
            ),
            Request::SoundboardStatus => Response::SoundboardStatus {
                status: self.soundboard_status_snapshot(),
            },
            Request::SoundboardOpenSurface { open, surface } => {
                self.soundboard_open_surface(open, surface.as_deref().unwrap_or("default"))
            }
            Request::SoundboardLease { active } => self.soundboard_open_surface(active, "lease"),
            Request::SoundboardSetAllowAgent { allow } => self.soundboard_set_allow_agent(allow),
            Request::SoundboardRetry => self.soundboard_retry(),
            Request::SoundboardImportFolder {
                folder,
                bank_id,
                new_banks,
                link_only,
                max_files,
                info,
                by,
            } => self.soundboard_import_folder(
                &folder,
                bank_id.as_deref(),
                new_banks,
                link_only,
                max_files,
                info.as_ref(),
                by,
            ),
            Request::SoundboardLibraryList { query, tag } => {
                self.soundboard_library_list(query.as_deref(), tag.as_deref())
            }
            Request::SoundboardSetClipInfo { sha256, info, by } => {
                self.soundboard_set_clip_info(&sha256, &info, by)
            }
            Request::SoundboardExportBank {
                bank_id,
                folder,
                by,
            } => self.soundboard_export_bank(&bank_id, &folder, by),
            Request::SoundboardImportBank { folder, by } => {
                self.soundboard_import_bank(&folder, by)
            }
            Request::SoundboardCredits { bank_id } => self.soundboard_credits(bank_id.as_deref()),
            _ => err("Unexpected non-soundboard request."),
        }
    }

    fn soundboard_list(&self, bank_id: Option<&str>) -> Response {
        self.soundboard_fx_refresh();
        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let mut st = lock(&self.soundboard().state);
        let now = Instant::now();
        st.prune_finished_voices(now);
        let banks = match st.load_banks() {
            Ok(b) => b,
            Err(msg) => return err(msg),
        };
        let filtered: Vec<Bank> = match bank_id {
            Some(id) => {
                let Some(found) = banks.into_iter().find(|b| b.id == id) else {
                    return err(format!("Soundboard bank {id:?} was not found."));
                };
                vec![found]
            }
            None => banks,
        };
        let ipc_banks = st.build_ipc_banks(&filtered, now);
        let status = st.status_snapshot(available, reason, recording_soundboard, now);
        Response::SoundboardList {
            banks: ipc_banks,
            status,
        }
    }

    fn soundboard_create_bank(
        &self,
        name: &str,
        explicit_id: Option<&str>,
        by: StudioCaller,
    ) -> Response {
        if let Err(e) = validate_name("bank", name) {
            return err(e.to_string());
        }
        let clean_name = name.trim().to_owned();
        let bank_id = match explicit_id {
            Some(id) => {
                if let Err(e) = validate_id("bank", id) {
                    return err(e.to_string());
                }
                id.to_owned()
            }
            None => sanitize_id(&clean_name, "bank"),
        };

        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (ipc_bank, all_ipc_banks, status) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let existing = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            // On a fresh store without clips_dir, materialize the virtual empty default before adding
            // another bank so `"default"` remains available at index 0. (When clips_dir is set,
            // `load_banks` already initialized `"bank-1"` with `"Test Tone"`.)
            let persisted_empty = st.config.clips_dir.is_none()
                && st
                    .config
                    .banks_dir
                    .as_ref()
                    .is_some_and(|dir| BankStore::new(dir).list().is_ok_and(|l| l.is_empty()));
            if persisted_empty
                && bank_id != "default"
                && let Err(msg) = st.save_bank(&Bank::empty_default())
            {
                return err(msg);
            }
            let existing = if persisted_empty && bank_id == "default" {
                Vec::new()
            } else {
                existing
            };
            let snap_before = st.capture_undo_snapshot(existing.clone());
            if existing.len() >= MAX_BANKS {
                return err(format!(
                    "Cannot create soundboard bank: maximum of {MAX_BANKS} banks reached."
                ));
            }
            if existing.iter().any(|b| b.id == bank_id) {
                return err(format!(
                    "A soundboard bank with id {bank_id:?} already exists."
                ));
            }
            let used_indices: HashSet<u8> = existing.iter().map(|b| b.index).collect();
            let Some(next_idx) = (0..MAX_BANKS as u8).find(|i| !used_indices.contains(i)) else {
                return err(format!(
                    "Cannot create soundboard bank: maximum of {MAX_BANKS} banks reached."
                ));
            };
            let bank = match Bank::new(bank_id.clone(), clean_name, next_idx) {
                Ok(b) => b,
                Err(e) => return err(e.to_string()),
            };
            if let Err(msg) = st.save_bank(&bank) {
                return err(msg);
            }
            st.active_bank_id = Some(bank.id.clone());
            st.push_undo(SoundboardUndoStep {
                by,
                banks_changed: true,
                snapshot: snap_before,
            });
            let all = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let ipc_bank = st.build_ipc_bank(&bank, now);
            let all_ipc = st.build_ipc_banks(&all, now);
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (ipc_bank, all_ipc, status)
        };

        self.broadcast(&Event::SoundboardChanged {
            banks: all_ipc_banks,
            status: Box::new(status),
        });
        Response::SoundboardBank { bank: ipc_bank }
    }

    fn soundboard_rename_bank(&self, bank_id: &str, name: &str) -> Response {
        if let Err(e) = validate_id("bank", bank_id) {
            return err(e.to_string());
        }
        if let Err(e) = validate_name("bank", name) {
            return err(e.to_string());
        }
        let clean_name = name.trim().to_owned();

        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (ipc_bank, all_ipc_banks, status) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let snap_before = st.capture_undo_snapshot(banks.clone());
            let Some(mut bank) = banks.into_iter().find(|b| b.id == bank_id) else {
                return err(format!("Soundboard bank {bank_id:?} was not found."));
            };
            bank.name = clean_name;
            if let Err(msg) = st.save_bank(&bank) {
                return err(msg);
            }
            st.push_undo(SoundboardUndoStep {
                by: StudioCaller::User,
                banks_changed: true,
                snapshot: snap_before,
            });
            let all = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let ipc_bank = st.build_ipc_bank(&bank, now);
            let all_ipc = st.build_ipc_banks(&all, now);
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (ipc_bank, all_ipc, status)
        };

        self.broadcast(&Event::SoundboardChanged {
            banks: all_ipc_banks,
            status: Box::new(status),
        });
        Response::SoundboardBank { bank: ipc_bank }
    }

    fn soundboard_delete_bank(&self, bank_id: &str) -> Response {
        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (all_ipc_banks, status, reload_bank) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let banks_before = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let snap_before = st.capture_undo_snapshot(banks_before);
            if let Err(msg) = st.delete_bank(bank_id) {
                return err(msg);
            }
            st.push_undo(SoundboardUndoStep {
                by: StudioCaller::User,
                banks_changed: true,
                snapshot: snap_before,
            });
            let all = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let reload = if st.engine_loaded_bank.is_none() {
                all.first().map(|b| b.id.clone())
            } else {
                None
            };
            let all_ipc = st.build_ipc_banks(&all, now);
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (all_ipc, status, reload)
        };

        if let Some(b_id) = reload_bank
            && self.engine_running()
        {
            self.sync_soundboard_to_engine(Some(&b_id));
        }
        self.sync_soundboard_idle_timer();
        self.broadcast(&Event::SoundboardChanged {
            banks: all_ipc_banks,
            status: Box::new(status),
        });
        Response::SoundboardBankDeleted {
            bank_id: bank_id.to_owned(),
        }
    }

    fn soundboard_select_bank(&self, bank_id: &str) -> Response {
        if let Err(e) = validate_id("bank", bank_id) {
            return err(e.to_string());
        }
        self.ensure_soundboard_pipewire_probed();
        let is_recording = self.is_recording_active();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (status, need_preload) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            if !banks.iter().any(|b| b.id == bank_id) {
                return err(format!("Soundboard bank {bank_id:?} was not found."));
            }
            st.active_bank_id = Some(bank_id.to_owned());
            let preload = st.lease_active || is_recording;
            (
                st.status_snapshot(available, reason, recording_soundboard, now),
                preload,
            )
        };
        if need_preload && self.engine_running() {
            self.sync_soundboard_to_engine(Some(bank_id));
        }
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status.clone()),
        });
        Response::SoundboardStatus { status }
    }

    fn soundboard_undo(&self, by: StudioCaller) -> Response {
        self.ensure_soundboard_pipewire_probed();
        let is_recording = self.is_recording_active();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (all_ipc_banks, status, reload_engine, sync_mix) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let Some(top) = st.undo_stack.last() else {
                return err("Nothing to undo in the soundboard.");
            };
            if by == StudioCaller::Agent && top.by != StudioCaller::Agent {
                return err(
                    "Cannot undo: the latest soundboard change was made by the person, not the \
                     assistant.",
                );
            }
            if by == StudioCaller::Agent
                && !top.banks_changed
                && !st.allow_agent_soundboard
                && (is_recording || st.virtual_source_active())
            {
                return err(
                    "Changing soundboard levels while recording or streaming requires enabling \
                     'Allow the assistant to trigger soundboard clips' in Norse Voice.",
                );
            }
            let banks_changed = top.banks_changed;
            let snap = top.snapshot.clone();
            if banks_changed && let Err(msg) = st.restore_banks(snap.banks_before.clone()) {
                return err(msg);
            }
            let _ = st.undo_stack.pop();
            if banks_changed {
                st.active_pads.retain(|v| {
                    snap.banks_before
                        .iter()
                        .find(|b| b.id == v.bank_id)
                        .is_some_and(|b| b.pads.iter().any(|p| p.id == v.pad_id))
                });
            }
            st.active_bank_id = snap.active_bank_id;
            st.unavailable_pads = snap.unavailable_pads;
            let level_changed = (st.gain_db - snap.gain_db).abs() > f32::EPSILON
                || st.mute != snap.mute
                || st.duck != snap.duck;
            st.gain_db = snap.gain_db;
            st.mute = snap.mute;
            st.duck = snap.duck;
            if level_changed && let Err(why) = st.save_bus() {
                self.guard().warn(
                    "soundboard.bus-save",
                    format!("Could not save the soundboard levels: {why}"),
                );
            }
            st.cue_only = snap.cue_only;
            st.send_to_virtual_source = snap.send_to_virtual_source;

            let all = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let reload = banks_changed
                && (st.lease_active || is_recording || st.engine_loaded_bank.is_some());
            if reload {
                st.engine_loaded_bank = None;
            }
            let all_ipc = st.build_ipc_banks(&all, now);
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (all_ipc, status, reload, level_changed)
        };

        if self.engine_running() {
            if sync_mix {
                let _ = self.sb_command(&EngineCommand::SoundboardSetMix {
                    gain_db: status.gain_db,
                    mute: status.mute,
                    duck_db: if status.duck { SOUNDBOARD_DUCK_DB } else { 0.0 },
                });
            }
            if reload_engine {
                self.sync_soundboard_to_engine(status.active_bank_id.as_deref());
            }
        }
        self.sync_soundboard_idle_timer();
        self.broadcast(&Event::SoundboardChanged {
            banks: all_ipc_banks.clone(),
            status: Box::new(status.clone()),
        });
        Response::SoundboardList {
            banks: all_ipc_banks,
            status,
        }
    }

    fn soundboard_configure_pad(&self, params: ConfigurePadParams) -> Response {
        if let Err(e) = validate_id("bank", &params.bank_id) {
            return err(e.to_string());
        }
        if let Err(e) = validate_id("pad", &params.pad_id) {
            return err(e.to_string());
        }
        if let Some(ref lbl) = params.label
            && let Err(e) = validate_name("pad", lbl)
        {
            return err(e.to_string());
        }
        if let Some(g) = params.gain_db
            && (!g.is_finite() || !(MIN_MANUAL_GAIN_DB..=MAX_MANUAL_GAIN_DB).contains(&g))
        {
            return err(format!(
                "Pad gain_db ({g}) must be finite and within {MIN_MANUAL_GAIN_DB}..=+{MAX_MANUAL_GAIN_DB} dB."
            ));
        }

        let validated_audio = match params.audio_path.as_deref() {
            Some(path) => match validate_clip_source_path(path, params.by) {
                Ok(p) => Some(p),
                Err(msg) => return err(msg),
            },
            None => None,
        };

        if params.by == StudioCaller::Agent && params.send_to_virtual_source == Some(true) {
            return err(
                "Refused: the assistant cannot turn on routing to the virtual source (D33).",
            );
        }

        // Decode and measure the new clip BEFORE taking the soundboard lock (F9): a big file must
        // not hold up Play, Stop all, or the status for seconds.
        let prepared_clip = match validated_audio.as_deref() {
            Some(src) => {
                let clips_dir = lock(&self.soundboard().state).config.clips_dir.clone();
                match self.prepare_clip(src, clips_dir.as_deref(), params.link_only, params.by) {
                    Ok(res) => Some(res),
                    Err(msg) => return err(msg),
                }
            }
            None => None,
        };

        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (ipc_pad, all_ipc_banks, status, reload_engine) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let snap_before = st.capture_undo_snapshot(banks.clone());
            let Some(mut bank) = banks.into_iter().find(|b| b.id == params.bank_id) else {
                return err(format!(
                    "Soundboard bank {:?} was not found.",
                    params.bank_id
                ));
            };

            let existing_idx = bank.pads.iter().position(|p| p.id == params.pad_id);
            if let Some(g) = params.gain_db {
                let current_gain = existing_idx.map_or(0.0, |idx| bank.pads[idx].gain_db);
                if params.by == StudioCaller::Agent
                    && (g - current_gain).abs() > MAX_AGENT_GAIN_STEP_DB
                {
                    return err(format!(
                        "Refused: assistant pad gain changes are limited to ±{MAX_AGENT_GAIN_STEP_DB} dB per call."
                    ));
                }
            }
            let mut pad = match existing_idx {
                Some(idx) => bank.pads[idx].clone(),
                None => {
                    if bank.pads.len() >= MAX_PADS_PER_BANK {
                        return err(format!(
                            "Bank {:?} already has {MAX_PADS_PER_BANK} pads.",
                            bank.id
                        ));
                    }
                    let Some(ref src) = validated_audio else {
                        return err(format!(
                            "Pad {:?} does not exist in bank {:?}; provide audio_path or use \
                             soundboard-import-clip first.",
                            params.pad_id, params.bank_id
                        ));
                    };
                    let Some((clip, loudness)) = prepared_clip.clone() else {
                        return err("The clip could not be prepared.");
                    };
                    let label = params
                        .label
                        .clone()
                        .unwrap_or_else(|| default_label_from_path(src, &params.pad_id));
                    let mut p = Pad::new(params.pad_id.clone(), label, clip);
                    p.loudness = Some(loudness);
                    p
                }
            };

            if existing_idx.is_some()
                && let Some((c, loudness)) = prepared_clip
            {
                pad.clip = c;
                pad.loudness = Some(loudness);
                fit_trim_to_clip(&mut pad);
            }
            if let Some(g) = params.gain_db {
                pad.gain_db = g;
            }
            if let Some(slot) = params.slot {
                pad.slot = Some(slot);
            }
            if let Some(lbl) = params.label {
                pad.label = lbl.trim().to_owned();
            }
            if let Some(tint) = params.tint {
                pad.tint = Some(map_tint_from_ipc(tint));
            }
            if let Some(mode) = params.mode {
                pad.mode = map_play_mode_from_ipc(mode);
            }
            if let Some(start_ms) = params.trim_start_ms {
                pad.trim_start_ms = start_ms;
            }
            if let Some(end_ms) = params.trim_end_ms {
                pad.trim_end_ms = Some(end_ms);
            }
            if let Some(fi) = params.fade_in_ms {
                pad.fade_in_ms = fi;
            }
            if let Some(fo) = params.fade_out_ms {
                pad.fade_out_ms = fo;
            }
            if let Some(norm) = params.normalize {
                pad.normalize = norm;
            }
            if let Some(sv) = params.send_to_virtual_source {
                pad.send_to_virtual_source = sv;
            }
            if let Some(co) = params.cue_only {
                pad.cue_only = co;
            }

            if let Some(idx) = existing_idx {
                bank.pads[idx] = pad.clone();
            } else {
                bank.pads.push(pad.clone());
            }
            if let Err(msg) = st.save_bank(&bank) {
                return err(msg);
            }
            st.push_undo(SoundboardUndoStep {
                by: params.by,
                banks_changed: true,
                snapshot: snap_before,
            });
            st.unavailable_pads
                .remove(&(params.bank_id.clone(), params.pad_id.clone()));
            let reload = st
                .engine_loaded_bank
                .as_ref()
                .is_some_and(|(b, _)| b == &params.bank_id);
            let all = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let ipc_pad = st.build_ipc_pad(&pad, &bank.id, now);
            let all_ipc = st.build_ipc_banks(&all, now);
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (ipc_pad, all_ipc, status, reload)
        };

        if reload_engine && self.engine_running() {
            self.sync_soundboard_to_engine(Some(&params.bank_id));
        }
        self.broadcast(&Event::SoundboardChanged {
            banks: all_ipc_banks,
            status: Box::new(status),
        });
        Response::SoundboardPad {
            bank_id: params.bank_id,
            pad: ipc_pad,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn soundboard_import_clip(
        &self,
        bank_id: &str,
        source_path: &Path,
        explicit_pad_id: Option<&str>,
        slot: Option<u8>,
        label: Option<&str>,
        link_only: bool,
        normalize: bool,
        by: StudioCaller,
    ) -> Response {
        if let Err(e) = validate_id("bank", bank_id) {
            return err(e.to_string());
        }
        let validated_src = match validate_clip_source_path(source_path, by) {
            Ok(p) => p,
            Err(msg) => return err(msg),
        };
        let derived_label = label
            .map(|l| l.trim().to_owned())
            .unwrap_or_else(|| default_label_from_path(&validated_src, "clip"));
        if let Err(e) = validate_name("pad", &derived_label) {
            return err(e.to_string());
        }
        // An explicit pad id means "replace this pad's clip". Without one this is "add a sound":
        // the id comes from the name and is made unique, so an existing pad is never overwritten
        // (F41).
        let explicit_id = match explicit_pad_id {
            Some(id) => {
                if let Err(e) = validate_id("pad", id) {
                    return err(e.to_string());
                }
                Some(id.to_owned())
            }
            None => None,
        };
        let base_pad_id = sanitize_id(&derived_label, "pad");

        // Cheap checks first, then decode and measure outside the soundboard lock (F9).
        let clips_dir = {
            let st = lock(&self.soundboard().state);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let Some(bank) = banks.iter().find(|b| b.id == bank_id) else {
                return err(format!("Soundboard bank {bank_id:?} was not found."));
            };
            let is_new = explicit_id
                .as_deref()
                .is_none_or(|id| !bank.pads.iter().any(|p| p.id == id));
            if is_new && bank.pads.len() >= MAX_PADS_PER_BANK {
                return err(format!(
                    "Bank {:?} already has {MAX_PADS_PER_BANK} pads.",
                    bank.id
                ));
            }
            st.config.clips_dir.clone()
        };
        let (clip, loudness) =
            match self.prepare_clip(&validated_src, clips_dir.as_deref(), link_only, by) {
                Ok(res) => res,
                Err(msg) => return err(msg),
            };

        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (ipc_pad, all_ipc_banks, status, reload_engine) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let snap_before = st.capture_undo_snapshot(banks.clone());
            let Some(mut bank) = banks.into_iter().find(|b| b.id == bank_id) else {
                return err(format!("Soundboard bank {bank_id:?} was not found."));
            };
            let pad_id = explicit_id
                .clone()
                .unwrap_or_else(|| unique_pad_id(&bank, &base_pad_id));
            let existing_idx = bank.pads.iter().position(|p| p.id == pad_id);
            if existing_idx.is_none() && bank.pads.len() >= MAX_PADS_PER_BANK {
                return err(format!(
                    "Bank {:?} already has {MAX_PADS_PER_BANK} pads.",
                    bank.id
                ));
            }
            let mut pad = match existing_idx {
                Some(idx) => {
                    let mut p = bank.pads[idx].clone();
                    p.clip = clip;
                    p.label = derived_label;
                    p.loudness = Some(loudness);
                    fit_trim_to_clip(&mut p);
                    p
                }
                None => {
                    let mut p = Pad::new(pad_id.clone(), derived_label, clip);
                    p.loudness = Some(loudness);
                    p
                }
            };
            if let Some(s) = slot {
                pad.slot = Some(s);
            }
            pad.normalize = normalize;
            if let Some(idx) = existing_idx {
                bank.pads[idx] = pad.clone();
            } else {
                bank.pads.push(pad.clone());
            }
            if let Err(msg) = st.save_bank(&bank) {
                return err(msg);
            }
            st.push_undo(SoundboardUndoStep {
                by,
                banks_changed: true,
                snapshot: snap_before,
            });
            st.unavailable_pads
                .remove(&(bank_id.to_owned(), pad.id.clone()));
            let reload = st
                .engine_loaded_bank
                .as_ref()
                .is_some_and(|(b, _)| b == bank_id);
            let all = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let ipc_pad = st.build_ipc_pad(&pad, &bank.id, now);
            let all_ipc = st.build_ipc_banks(&all, now);
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (ipc_pad, all_ipc, status, reload)
        };

        if reload_engine && self.engine_running() {
            self.sync_soundboard_to_engine(Some(bank_id));
        }
        self.broadcast(&Event::SoundboardChanged {
            banks: all_ipc_banks,
            status: Box::new(status),
        });
        Response::SoundboardPad {
            bank_id: bank_id.to_owned(),
            pad: ipc_pad,
        }
    }

    fn soundboard_clear_pad(&self, bank_id: &str, pad_id: &str, by: StudioCaller) -> Response {
        if let Err(e) = validate_id("bank", bank_id) {
            return err(e.to_string());
        }
        if let Err(e) = validate_id("pad", pad_id) {
            return err(e.to_string());
        }

        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (ipc_bank, all_ipc_banks, status, reload_engine) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let snap_before = st.capture_undo_snapshot(banks.clone());
            let Some(mut bank) = banks.into_iter().find(|b| b.id == bank_id) else {
                return err(format!("Soundboard bank {bank_id:?} was not found."));
            };
            let before = bank.pads.len();
            bank.pads.retain(|p| p.id != pad_id);
            if bank.pads.len() == before {
                return err(format!("Pad {pad_id:?} was not found in bank {bank_id:?}."));
            }
            if let Err(msg) = st.save_bank(&bank) {
                return err(msg);
            }
            st.push_undo(SoundboardUndoStep {
                by,
                banks_changed: true,
                snapshot: snap_before,
            });
            st.active_pads
                .retain(|v| !(v.bank_id == bank_id && v.pad_id == pad_id));
            st.fx_voices
                .retain(|v| !(v.bank_id == bank_id && v.pad_id == pad_id));
            st.fx_holds
                .retain(|h| !(h.bank_id == bank_id && h.pad_id == pad_id));
            st.unavailable_pads
                .remove(&(bank_id.to_owned(), pad_id.to_owned()));
            let reload = st
                .engine_loaded_bank
                .as_ref()
                .is_some_and(|(b, _)| b == bank_id);
            let all = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let ipc_bank = st.build_ipc_bank(&bank, now);
            let all_ipc = st.build_ipc_banks(&all, now);
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (ipc_bank, all_ipc, status, reload)
        };

        if reload_engine && self.engine_running() {
            let _ = self.sb_command(&EngineCommand::SoundboardStop {
                pad_id: pad_id.to_owned(),
                fade_ms: None,
            });
            self.sync_soundboard_to_engine(Some(bank_id));
        }
        self.sync_soundboard_idle_timer();
        self.broadcast(&Event::SoundboardChanged {
            banks: all_ipc_banks,
            status: Box::new(status),
        });
        Response::SoundboardBank { bank: ipc_bank }
    }

    fn soundboard_play(
        &self,
        bank_id: Option<&str>,
        pad_id: &str,
        cue_only: bool,
        by: StudioCaller,
    ) -> Response {
        // A voice effect pad makes no sound: it goes through `voice-fx-set` with the caller's
        // identity (so the assistant's limits hold) and needs neither the audio engine nor the
        // soundboard switch (VX8).
        let fx_pad = lock(&self.soundboard().state).fx_pad(bank_id, pad_id);
        if let Some((fx_bank, pad)) = fx_pad {
            if !self.experimental().voice_fx {
                return err(nv_ipc::VOICE_FX_PAD_OFF);
            }
            if by == StudioCaller::Agent {
                let now = Instant::now();
                let mut st = lock(&self.soundboard().state);
                let cutoff = now - Duration::from_secs(1);
                while st.agent_play_times.front().is_some_and(|t| *t <= cutoff) {
                    st.agent_play_times.pop_front();
                }
                if st.agent_play_times.len() >= MAX_AGENT_PLAYS_PER_SEC {
                    return err(format!(
                        "Rate limit exceeded: the assistant may trigger at most \
                         {MAX_AGENT_PLAYS_PER_SEC} soundboard pads per second."
                    ));
                }
            }
            let answer = self.soundboard_fx_press(&fx_bank, &pad, by);
            // Only a press that was carried out counts against the rate limit.
            if by == StudioCaller::Agent && !matches!(answer, Response::Error { .. }) {
                lock(&self.soundboard().state)
                    .agent_play_times
                    .push_back(Instant::now());
            }
            return answer;
        }
        self.ensure_soundboard_pipewire_probed();
        if let Err(why) = self.sentinel().check_soundboard() {
            return err(format!(
                "Soundboard playback is switched off ({why}). Fix the cause, then press Try \
                 again in the Soundboard tab or run `norse-voice-ctl soundboard retry`."
            ));
        }

        // Check recording state BEFORE acquiring `soundboard.state` lock to keep lock order acyclic.
        let is_recording = self.is_recording_active();
        let recording_soundboard = self.is_recording_soundboard();

        #[allow(clippy::large_enum_variant)]
        enum Prep {
            ToggledOff {
                pad_id: String,
                fade_out_ms: u64,
                status: SoundboardStatus,
            },
            ClipFault {
                message: String,
                banks: Vec<SoundboardBank>,
                status: SoundboardStatus,
            },
            Ready {
                bank_id: String,
                pad: Pad,
                effective_cue_only: bool,
                duration_ms: Option<u64>,
                need_lease: bool,
            },
        }

        let prep = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);

            if by == StudioCaller::Agent
                && !st.allow_agent_soundboard
                && (is_recording || st.virtual_source_active())
            {
                return err(
                    "Playing soundboard clips while recording or streaming requires enabling \
                     'Allow the assistant to trigger soundboard clips' in Norse Voice."
                        .to_owned(),
                );
            }

            if by == StudioCaller::Agent {
                let cutoff = now - Duration::from_secs(1);
                while st.agent_play_times.front().is_some_and(|t| *t <= cutoff) {
                    st.agent_play_times.pop_front();
                }
                if st.agent_play_times.len() >= MAX_AGENT_PLAYS_PER_SEC {
                    return err(format!(
                        "Rate limit exceeded: the assistant may trigger at most \
                         {MAX_AGENT_PLAYS_PER_SEC} soundboard clips per second."
                    ));
                }
            }

            let banks = match st.load_banks() {
                Ok(b) => b,
                Err(msg) => return err(msg),
            };
            let target_bank_id = bank_id
                .map(str::to_owned)
                .or_else(|| st.active_bank_id.clone())
                .or_else(|| banks.first().map(|b| b.id.clone()));
            let Some(target_bank_id) = target_bank_id else {
                return err("No soundboard bank is available.");
            };
            let Some(bank) = banks.iter().find(|b| b.id == target_bank_id) else {
                return err(format!("Soundboard bank {target_bank_id:?} was not found."));
            };
            let Some(pad) = bank.pads.iter().find(|p| p.id == pad_id).cloned() else {
                return err(format!(
                    "Pad {pad_id:?} was not found in bank {target_bank_id:?}."
                ));
            };

            if by == StudioCaller::Agent {
                st.agent_play_times.push_back(now);
            }

            // Toggle and Loop stop when triggered again ("until triggered again"), from every
            // route: the app, the CLI, global keys, and the assistant (F44).
            if matches!(pad.mode, PlayMode::Toggle | PlayMode::Loop)
                && let Some(pos) = st
                    .active_pads
                    .iter()
                    .position(|v| v.bank_id == bank.id && v.pad_id == pad.id)
            {
                st.active_pads.remove(pos);
                let (available, reason) = self.soundboard_guard_status();
                let status = st.status_snapshot(available, reason, recording_soundboard, now);
                Prep::ToggledOff {
                    pad_id: pad.id.clone(),
                    fade_out_ms: pad.fade_out_ms,
                    status,
                }
            } else {
                let clip_path = resolve_clip_path(&pad.clip, st.config.clips_dir.as_deref());
                match clip_path.and_then(|p| probe_clip_file(&p)) {
                    Ok(probed_ms) => {
                        st.unavailable_pads
                            .remove(&(bank.id.clone(), pad.id.clone()));
                        let duration_ms = effective_pad_duration_ms(&pad, probed_ms);
                        let effective_cue_only = cue_only || st.cue_only || pad.cue_only;
                        Prep::Ready {
                            bank_id: bank.id.clone(),
                            pad,
                            effective_cue_only,
                            duration_ms,
                            need_lease: !st.lease_active,
                        }
                    }
                    Err(why) => {
                        let msg = format!("Soundboard pad {:?} failed to load: {why}", pad.label);
                        st.unavailable_pads
                            .insert((bank.id.clone(), pad.id.clone()), msg.clone());
                        st.active_pads
                            .retain(|v| !(v.bank_id == bank.id && v.pad_id == pad.id));
                        // A missing file is that pad's problem; it never counts towards
                        // switching the whole soundboard off (F39). An unreadable file still does.
                        if st.clip_file_missing(&pad) {
                            self.guard().warn("soundboard.clip", &msg);
                        } else {
                            let _still_enabled = self.sentinel().soundboard_failed(&msg);
                        }
                        let (available, reason) = self.soundboard_guard_status();
                        let ipc_banks = st.build_ipc_banks(&banks, now);
                        let status =
                            st.status_snapshot(available, reason, recording_soundboard, now);
                        Prep::ClipFault {
                            message: msg,
                            banks: ipc_banks,
                            status,
                        }
                    }
                }
            }
        };

        match prep {
            Prep::ToggledOff {
                pad_id,
                fade_out_ms,
                status,
            } => {
                self.studio_soundboard_hit_stopped(Some(&pad_id));
                if self.engine_running() {
                    let _ = self.sb_command(&EngineCommand::SoundboardStop {
                        pad_id,
                        fade_ms: Some(fade_out_ms),
                    });
                }
                self.sync_soundboard_idle_timer();
                self.broadcast(&Event::SoundboardState {
                    status: Box::new(status.clone()),
                });
                Response::SoundboardStatus { status }
            }
            Prep::ClipFault {
                message,
                banks,
                status,
            } => {
                self.sync_soundboard_idle_timer();
                self.broadcast(&Event::SoundboardChanged {
                    banks,
                    status: Box::new(status.clone()),
                });
                self.broadcast(&Event::SoundboardState {
                    status: Box::new(status),
                });
                err(message)
            }
            Prep::Ready {
                bank_id,
                pad,
                effective_cue_only,
                duration_ms,
                need_lease,
            } => {
                if need_lease {
                    if let Err(msg) = self.acquire_playback_lease() {
                        return err(msg);
                    }
                    if let Err(why) = self.sb_command(&EngineCommand::SoundboardOpen { sink: None })
                    {
                        self.release_playback_lease();
                        return err(format!("The soundboard could not start playing: {why}"));
                    }
                }
                let need_load = {
                    let st = lock(&self.soundboard().state);
                    let engine_gen = self.engine_generation();
                    need_lease
                        || engine_gen.is_some_and(|g| {
                            st.engine_loaded_bank.as_ref() != Some(&(bank_id.clone(), g))
                        })
                };
                if need_load {
                    self.sync_soundboard_to_engine(Some(&bank_id));
                }
                let play_cmd = EngineCommand::SoundboardPlay {
                    pad_id: pad.id.clone(),
                    cue_only: Some(effective_cue_only),
                    gain_db: 0.0,
                    mode: Some(map_play_mode_to_audio(pad.mode)),
                };
                if let Err(why) = self.sb_command(&play_cmd) {
                    if need_lease {
                        let _ = self.sb_command(&EngineCommand::SoundboardClose);
                        self.release_playback_lease();
                    }
                    return err(format!("The pad could not be played: {why}"));
                }

                // A pad heard in the recording becomes a `[[soundboard_hit]]` of the take
                // (soundboard.md F2 step 1, F7).
                if !effective_cue_only {
                    self.studio_soundboard_hit(
                        &bank_id,
                        &pad.id,
                        &pad.label,
                        by,
                        duration_ms,
                        pad.mode == PlayMode::OneShot,
                    );
                }
                let status = {
                    let mut st = lock(&self.soundboard().state);
                    let now = Instant::now();
                    st.prune_finished_voices(now);
                    if need_lease {
                        st.lease_active = true;
                    }
                    st.active_bank_id = Some(bank_id.clone());
                    // Retrigger resets existing voice for this pad without tearing down the stream.
                    st.active_pads
                        .retain(|v| !(v.bank_id == bank_id && v.pad_id == pad.id));
                    st.active_pads.push(ActivePadVoice {
                        bank_id,
                        pad_id: pad.id,
                        label: pad.label,
                        mode: pad.mode,
                        cue_only: effective_cue_only,
                        started_at: now,
                        duration_ms,
                        reported_position_ms: None,
                        engine_confirmed: false,
                        by,
                    });
                    let (available, reason) = self.soundboard_guard_status();
                    st.status_snapshot(available, reason, recording_soundboard, now)
                };
                self.sync_soundboard_idle_timer();
                self.broadcast(&Event::SoundboardState {
                    status: Box::new(status.clone()),
                });
                Response::SoundboardStatus { status }
            }
        }
    }

    fn soundboard_stop(&self, pad_id: &str, fade_ms: Option<u64>, by: StudioCaller) -> Response {
        // A voice effect pad that is held or on: release it. Anything else stops as sound.
        if let Some(answer) = self.soundboard_fx_release(pad_id, by) {
            return answer;
        }
        self.ensure_soundboard_pipewire_probed();
        self.studio_soundboard_hit_stopped(Some(pad_id));
        if self.engine_running() {
            let _ = self.sb_command(&EngineCommand::SoundboardStop {
                pad_id: pad_id.to_owned(),
                fade_ms,
            });
        }
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let status = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            st.active_pads.retain(|v| v.pad_id != pad_id);
            st.status_snapshot(available, reason, recording_soundboard, now)
        };
        self.sync_soundboard_idle_timer();
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status.clone()),
        });
        Response::SoundboardStatus { status }
    }

    fn soundboard_stop_all(&self, fade_ms: Option<u64>, by: StudioCaller) -> Response {
        // Held voice effect pads go back to what they found; toggled effects stay (see
        // `voice_fx.rs`).
        self.soundboard_fx_release_all(by);
        self.ensure_soundboard_pipewire_probed();
        self.studio_soundboard_hit_stopped(None);
        if self.engine_running() {
            let _ = self.sb_command(&EngineCommand::SoundboardStopAll { fade_ms });
        }
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let status = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.active_pads.clear();
            st.status_snapshot(available, reason, recording_soundboard, now)
        };
        self.sync_soundboard_idle_timer();
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status.clone()),
        });
        Response::SoundboardStatus { status }
    }

    fn soundboard_set_level(
        &self,
        gain_db: Option<f32>,
        mute: Option<bool>,
        duck: Option<bool>,
        cue_only: Option<bool>,
        send_to_virtual_source: Option<bool>,
        role: ClientRole,
    ) -> Response {
        if let Some(g) = gain_db
            && (!g.is_finite() || !(MIN_BUS_GAIN_DB..=MAX_BUS_GAIN_DB).contains(&g))
        {
            return err(format!(
                "Soundboard gain_db ({g}) must be finite and within {MIN_BUS_GAIN_DB}..=+{MAX_BUS_GAIN_DB} dB."
            ));
        }

        self.ensure_soundboard_pipewire_probed();
        let is_recording = self.is_recording_active();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let status = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);

            if role == ClientRole::Mcp {
                if !st.allow_agent_soundboard && (is_recording || st.virtual_source_active()) {
                    return err(
                        "Changing soundboard levels while recording or streaming requires enabling \
                         'Allow the assistant to trigger soundboard clips' in Norse Voice."
                            .to_owned(),
                    );
                }
                if send_to_virtual_source == Some(true) && !st.send_to_virtual_source {
                    return err(
                        "Refused: MCP clients cannot enable routing to the Norse Voice Mix virtual \
                         source."
                            .to_owned(),
                    );
                }
                if let Some(g) = gain_db
                    && (g - st.gain_db).abs() > MAX_AGENT_GAIN_STEP_DB
                {
                    return err(format!(
                        "Refused: assistant soundboard gain changes are limited to \
                         ±{MAX_AGENT_GAIN_STEP_DB} dB per call."
                    ));
                }
                let cutoff = now - Duration::from_secs(1);
                while st.agent_level_times.front().is_some_and(|t| *t <= cutoff) {
                    st.agent_level_times.pop_front();
                }
                if st.agent_level_times.len() >= MAX_AGENT_LEVEL_CALLS_PER_SEC {
                    return err(format!(
                        "Rate limit exceeded: the assistant may adjust soundboard levels at most \
                         {MAX_AGENT_LEVEL_CALLS_PER_SEC} times per second."
                    ));
                }
                st.agent_level_times.push_back(now);
            }

            // The CLI may only claim routing to the Norse Voice Mix source while that source is
            // on (D17.54): the assistant lock would otherwise trust a stream that is not there
            // (F47). The app and the source itself set the real flag.
            if role == ClientRole::Cli
                && send_to_virtual_source == Some(true)
                && !st.external_virtual_source_active
            {
                return err(
                    "Norse Voice Mix is off, so routing to it cannot be turned on. Turn it on \
                     first with 'norse-voice-ctl voice-mix on'.",
                );
            }
            let snap_before = st.capture_undo_snapshot(Vec::new());
            let bus_before = (st.gain_db, st.mute, st.duck);
            let changed = gain_db.is_some_and(|g| (g - st.gain_db).abs() > f32::EPSILON)
                || mute.is_some_and(|m| m != st.mute)
                || duck.is_some_and(|d| d != st.duck)
                || cue_only.is_some_and(|c| c != st.cue_only)
                || send_to_virtual_source.is_some_and(|sv| sv != st.send_to_virtual_source);
            if let Some(g) = gain_db {
                st.gain_db = g;
            }
            if let Some(m) = mute {
                st.mute = m;
            }
            if let Some(d) = duck {
                st.duck = d;
            }
            if let Some(c) = cue_only {
                st.cue_only = c;
            }
            if let Some(sv) = send_to_virtual_source {
                st.send_to_virtual_source = sv;
            }
            if (st.gain_db, st.mute, st.duck) != bus_before
                && let Err(why) = st.save_bus()
            {
                self.guard().warn(
                    "soundboard.bus-save",
                    format!("Could not save the soundboard levels: {why}"),
                );
            }
            if changed {
                let caller = match role {
                    ClientRole::Mcp => StudioCaller::Agent,
                    ClientRole::App | ClientRole::Cli => StudioCaller::User,
                };
                st.push_undo(SoundboardUndoStep {
                    by: caller,
                    banks_changed: false,
                    snapshot: snap_before,
                });
            }
            st.status_snapshot(available, reason, recording_soundboard, now)
        };

        if self.engine_running() {
            let _ = self.sb_command(&EngineCommand::SoundboardSetMix {
                gain_db: status.gain_db,
                mute: status.mute,
                duck_db: if status.duck { SOUNDBOARD_DUCK_DB } else { 0.0 },
            });
        }
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status.clone()),
        });
        Response::SoundboardStatus { status }
    }

    /// Called when a client connection ends: the surfaces and leases it opened are let go. When
    /// that leaves no surface open anywhere, voices that never end by themselves (Loop, Toggle,
    /// Hold) are stopped, so a closed or crashed app does not leave a sound running with nobody
    /// to stop it (F40, F3, "zero at rest"). One-shot sounds play to their end. A sound started
    /// while another client still holds a surface open is left alone.
    pub(crate) fn soundboard_connection_closed(&self, surfaces: &HashSet<String>) {
        if surfaces.is_empty() {
            return;
        }
        let stop_ids = {
            let mut st = lock(&self.soundboard().state);
            for s in surfaces {
                st.surface_closed(s);
            }
            if st.open_surfaces.is_empty() {
                st.endless_voice_ids(Instant::now())
            } else {
                Vec::new()
            }
        };
        if !stop_ids.is_empty() {
            if self.engine_running() {
                for pad_id in &stop_ids {
                    let _ = self.sb_command(&EngineCommand::SoundboardStop {
                        pad_id: pad_id.clone(),
                        fade_ms: None,
                    });
                }
            }
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.active_pads
                .retain(|v| v.finite_end().is_some() && !v.is_finished_at(now));
        }
        self.sync_soundboard_idle_timer();
        self.broadcast_soundboard_state();
    }

    fn soundboard_open_surface(&self, open: bool, surface: &str) -> Response {
        let surface = if surface.trim().is_empty() {
            "default"
        } else {
            surface.trim()
        };
        self.ensure_soundboard_pipewire_probed();

        let need_lease = {
            let mut st = lock(&self.soundboard().state);
            if open {
                st.surface_opened(surface);
                st.idle_deadline = None;
                self.soundboard().timer_cv.notify_all();
                !st.lease_active
            } else {
                st.surface_closed(surface);
                false
            }
        };

        if need_lease {
            if let Err(msg) = self.acquire_playback_lease() {
                let mut st = lock(&self.soundboard().state);
                st.surface_closed(surface);
                return err(msg);
            }
            {
                let mut st = lock(&self.soundboard().state);
                st.lease_active = true;
            }
            let _ = self.sb_command(&EngineCommand::SoundboardOpen { sink: None });
            self.sync_soundboard_to_engine(None);
        }

        self.sync_soundboard_idle_timer();
        let status = self.soundboard_status_snapshot();
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status.clone()),
        });
        Response::SoundboardStatus { status }
    }

    fn soundboard_set_allow_agent(&self, allow: bool) -> Response {
        self.ensure_soundboard_pipewire_probed();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let status = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            st.allow_agent_soundboard = allow;
            st.status_snapshot(available, reason, recording_soundboard, now)
        };
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status.clone()),
        });
        Response::SoundboardStatus { status }
    }

    fn soundboard_retry(&self) -> Response {
        self.ensure_soundboard_pipewire_probed();
        self.sentinel().soundboard_retry();
        let recording_soundboard = self.is_recording_soundboard();
        let (available, reason) = self.soundboard_guard_status();
        let (banks, status) = {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            if available {
                st.unavailable_pads.clear();
            }
            let banks = st
                .load_banks()
                .map(|b| st.build_ipc_banks(&b, now))
                .unwrap_or_default();
            let status = st.status_snapshot(available, reason, recording_soundboard, now);
            (banks, status)
        };
        self.broadcast(&Event::SoundboardChanged {
            banks,
            status: Box::new(status.clone()),
        });
        self.broadcast(&Event::SoundboardState {
            status: Box::new(status.clone()),
        });
        Response::SoundboardStatus { status }
    }
}

struct ConfigurePadParams {
    bank_id: String,
    pad_id: String,
    slot: Option<u8>,
    label: Option<String>,
    tint: Option<SoundboardPadTint>,
    mode: Option<SoundboardPlayMode>,
    trim_start_ms: Option<u64>,
    trim_end_ms: Option<u64>,
    fade_in_ms: Option<u64>,
    fade_out_ms: Option<u64>,
    normalize: Option<bool>,
    gain_db: Option<f32>,
    send_to_virtual_source: Option<bool>,
    cue_only: Option<bool>,
    audio_path: Option<PathBuf>,
    link_only: bool,
    by: StudioCaller,
}

fn run_soundboard_idle_timer(weak: std::sync::Weak<Service>) {
    let sb = {
        let Some(svc) = weak.upgrade() else {
            return;
        };
        svc.soundboard_arc()
    };
    loop {
        enum WakeAction {
            Wait(Duration),
            VoicesFinished(Vec<(String, String)>),
            IdleExpired,
        }
        let action = {
            let mut st = lock(&sb.state);
            if st.shutting_down {
                return;
            }
            let now = Instant::now();
            let finished = st.take_finished_voices(now);
            if !finished.is_empty() {
                WakeAction::VoicesFinished(finished)
            } else if st.idle_deadline.is_some_and(|d| now >= d) {
                st.idle_deadline = None;
                if !st.open_surfaces.is_empty() || st.has_running_voices(now) || !st.lease_active {
                    return;
                }
                st.lease_active = false;
                WakeAction::IdleExpired
            } else {
                let next_voice = st.next_voice_end(now);
                let wake_at = match (st.idle_deadline, next_voice) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                let Some(wake_at) = wake_at else {
                    return;
                };
                WakeAction::Wait(wake_at.saturating_duration_since(now))
            }
        };
        match action {
            WakeAction::VoicesFinished(finished) => {
                if let Some(svc) = weak.upgrade() {
                    let status = svc.soundboard_status_snapshot();
                    for (bank_id, pad_id) in finished {
                        svc.broadcast(&Event::SoundboardPadFinished {
                            bank_id,
                            pad_id,
                            status: Box::new(status.clone()),
                        });
                    }
                    svc.broadcast(&Event::SoundboardState {
                        status: Box::new(status),
                    });
                } else {
                    return;
                }
            }
            WakeAction::IdleExpired => break,
            WakeAction::Wait(wait_for) => {
                let st = lock(&sb.state);
                if st.shutting_down
                    || (st.idle_deadline.is_none() && st.next_voice_end(Instant::now()).is_none())
                {
                    return;
                }
                let _ = sb.timer_cv.wait_timeout(st, wait_for);
            }
        }
    }

    if let Some(svc) = weak.upgrade() {
        {
            let mut st = lock(&sb.state);
            st.engine_loaded_bank = None;
        }
        let _ = svc.sb_command(&EngineCommand::SoundboardClose);
        svc.release_playback_lease();
        let status = svc.soundboard_status_snapshot();
        svc.broadcast(&Event::SoundboardState {
            status: Box::new(status),
        });
    }
}

/// The name a surface is kept under: trimmed, `"default"` when empty. A [`Request::SoundboardLease`]
/// is the surface `"lease"`.
pub(crate) fn surface_key(request: &Request) -> Option<(String, bool)> {
    match request {
        Request::SoundboardOpenSurface { open, surface } => {
            let name = surface.as_deref().map_or("", str::trim);
            Some((
                if name.is_empty() { "default" } else { name }.to_owned(),
                *open,
            ))
        }
        Request::SoundboardLease { active } => Some(("lease".to_owned(), *active)),
        _ => None,
    }
}

fn err(message: impl Into<String>) -> Response {
    Response::Error {
        message: message.into(),
    }
}

fn has_hidden_component(path: &Path) -> bool {
    path.components().any(|c| match c {
        Component::Normal(s) => s.to_str().is_none_or(|name| name.starts_with('.')),
        _ => false,
    })
}

fn is_supported_audio_ext(path: &Path) -> bool {
    nv_soundboard::is_supported_audio_path(path)
}

fn validate_clip_source_path(path: &Path, by: StudioCaller) -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    validate_clip_source_path_in(path, by, home.as_deref())
}

fn validate_clip_source_path_in(
    path: &Path,
    by: StudioCaller,
    home_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err("Clip path must be an absolute path.".to_owned());
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("Clip path must not contain '..' components.".to_owned());
    }
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_none_or(|n| n.starts_with('.'))
    {
        return Err("Hidden audio files are not allowed.".to_owned());
    }
    if !is_supported_audio_ext(path) {
        return Err(format!(
            "Clip file must have a supported audio extension (.{}).",
            nv_soundboard::SUPPORTED_AUDIO_EXTENSIONS.join(", .")
        ));
    }

    let canonical = fs::canonicalize(path)
        .map_err(|e| format!("Could not access clip file {}: {e}", path.display()))?;
    let meta = fs::metadata(&canonical)
        .map_err(|e| format!("Could not read clip metadata {}: {e}", canonical.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "Clip path {} is not a regular file.",
            canonical.display()
        ));
    }
    if canonical
        .file_name()
        .and_then(|n| n.to_str())
        .is_none_or(|n| n.starts_with('.'))
    {
        return Err("Hidden audio files are not allowed.".to_owned());
    }
    if !is_supported_audio_ext(&canonical) {
        return Err("Clip file must have a supported audio extension.".to_owned());
    }

    if by == StudioCaller::Agent {
        if meta.len() > MAX_AGENT_CLIP_BYTES {
            return Err(format!(
                "Clip file exceeds the assistant 50 MiB limit ({} bytes).",
                meta.len()
            ));
        }
        let home_path =
            home_dir.ok_or_else(|| "HOME is not set; cannot verify clip path.".to_owned())?;
        let home_canon = fs::canonicalize(home_path).map_err(|e| {
            format!(
                "HOME directory {} could not be resolved: {e}",
                home_path.display()
            )
        })?;
        if let Ok(raw_rel) = path.strip_prefix(home_path)
            && has_hidden_component(raw_rel)
        {
            return Err(
                "The assistant cannot load hidden files or files inside hidden folders.".to_owned(),
            );
        }
        if let Ok(raw_rel) = path.strip_prefix(&home_canon)
            && has_hidden_component(raw_rel)
        {
            return Err(
                "The assistant cannot load hidden files or files inside hidden folders.".to_owned(),
            );
        }
        let rel = canonical.strip_prefix(&home_canon).map_err(|_| {
            "The assistant can only load soundboard clips inside your home directory.".to_owned()
        })?;
        if has_hidden_component(rel) {
            return Err(
                "The assistant cannot load hidden files or files inside hidden folders.".to_owned(),
            );
        }
    } else {
        let in_temp = fs::canonicalize(std::env::temp_dir())
            .ok()
            .is_some_and(|tmp| canonical.starts_with(tmp));
        if !in_temp && has_hidden_component(&canonical) {
            return Err(
                "Hidden files and folders are not allowed for soundboard clips.".to_owned(),
            );
        }
    }

    Ok(canonical)
}

/// A pad id for a new pad in `bank`: `base`, or `base-2`, `base-3`, ... when that is taken.
fn unique_pad_id(bank: &Bank, base: &str) -> String {
    let taken = |id: &str| bank.pads.iter().any(|p| p.id == id);
    if !taken(base) {
        return base.to_owned();
    }
    for n in 2..=MAX_PADS_PER_BANK + 2 {
        let suffix = format!("-{n}");
        let keep = MAX_ID_LEN.saturating_sub(suffix.len());
        let stem: String = base.chars().take(keep).collect();
        let candidate = format!("{stem}{suffix}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    base.to_owned()
}

/// After a pad's clip is replaced: a trim that no longer fits the (shorter) new clip goes back to
/// the whole clip, instead of failing later with a message about the trim (F45).
fn fit_trim_to_clip(pad: &mut Pad) {
    let Some(duration_ms) = pad.clip.duration_ms else {
        return;
    };
    let start_too_late = pad.trim_start_ms >= duration_ms;
    let end_too_late = pad.trim_end_ms.is_some_and(|e| e > duration_ms);
    if start_too_late || end_too_late {
        pad.trim_start_ms = 0;
        pad.trim_end_ms = None;
    }
}

fn default_label_from_path(path: &Path, fallback: &str) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .chars()
        .take(64)
        .collect()
}

fn prepare_imported_clip(
    source: &Path,
    clips_dir: Option<&Path>,
    link_only: bool,
    by: StudioCaller,
) -> Result<(ClipRef, LoudnessMetadata), String> {
    let limits = DecodeLimits {
        max_file_bytes: if by == StudioCaller::Agent {
            MAX_AGENT_CLIP_BYTES
        } else {
            nv_soundboard::DEFAULT_MAX_FILE_BYTES
        },
        ..DecodeLimits::default()
    };
    let storage = if link_only || clips_dir.is_none() {
        ClipStorage::Linked
    } else {
        ClipStorage::Copied
    };
    let options = ClipImportOptions {
        storage,
        limits,
        normalization: NormalizationConfig::default(),
        thumbnail_points: nv_soundboard::DEFAULT_THUMB_POINTS,
    };
    let imported = nv_soundboard::import_clip(
        source,
        clips_dir.unwrap_or_else(|| Path::new(".")),
        &options,
    )
    .map_err(|e| e.to_string())?;
    Ok((imported.clip, imported.loudness))
}

fn build_engine_bank_specs(bank: &Bank, clips_dir: Option<&Path>) -> Vec<PadAudioSpec> {
    bank.pads
        .iter()
        .filter(|pad| !pad.is_voice_fx())
        .map(|pad| {
            let path = resolve_clip_path(&pad.clip, clips_dir)
                .unwrap_or_else(|_| PathBuf::from(&pad.clip.path));
            let norm_db = if pad.normalize {
                pad.loudness
                    .as_ref()
                    .map_or(0.0, |l| l.computed_gain_db as f32)
            } else {
                0.0
            };
            PadAudioSpec {
                pad_id: pad.id.clone(),
                label: format!("{}: {}", bank.name, pad.label),
                path,
                mode: map_play_mode_to_audio(pad.mode),
                trim_start_ms: pad.trim_start_ms,
                trim_end_ms: pad.trim_end_ms,
                fade_in_ms: pad.fade_in_ms,
                fade_out_ms: pad.fade_out_ms,
                gain_db: norm_db + pad.gain_db,
                cue_only: pad.cue_only,
                voice_mix: pad.send_to_virtual_source,
            }
        })
        .collect()
}

fn map_play_mode_to_audio(mode: PlayMode) -> AudioPlayMode {
    match mode {
        PlayMode::OneShot => AudioPlayMode::OneShot,
        PlayMode::Toggle => AudioPlayMode::Toggle,
        PlayMode::Hold => AudioPlayMode::Hold,
        PlayMode::Loop => AudioPlayMode::Loop,
    }
}

fn resolve_clip_path(clip: &ClipRef, clips_dir: Option<&Path>) -> Result<PathBuf, String> {
    match clip.storage {
        ClipStorage::Linked => Ok(PathBuf::from(&clip.path)),
        ClipStorage::Copied => {
            let Some(dir) = clips_dir else {
                return Ok(PathBuf::from(&clip.path));
            };
            if let Some(legacy_rel) = clip.path.strip_prefix("clips/") {
                Ok(dir.join(legacy_rel))
            } else {
                nv_soundboard::resolve_clip_path(dir, clip).map_err(|e| e.to_string())
            }
        }
    }
}

/// Verifies a soundboard clip file on disk is readable, non-empty, and has a valid container
/// header. Returns `Ok(Some(duration_ms))` for valid WAV files or `Ok(None)` for other formats.
fn probe_clip_file(path: &Path) -> Result<Option<u64>, String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("Clip file {} could not be read: {e}", path.display()))?;
    if !meta.is_file() || meta.len() < 12 {
        return Err(format!(
            "Clip file {} is missing, empty, or truncated.",
            path.display()
        ));
    }
    let mut f = fs::File::open(path)
        .map_err(|e| format!("Clip file {} could not be opened: {e}", path.display()))?;
    let mut header = [0u8; 4096];
    let n = f
        .read(&mut header)
        .map_err(|e| format!("Clip file {} could not be read: {e}", path.display()))?;
    let buf = &header[..n];
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    match ext.as_str() {
        "wav" | "bwf" => parse_wav_duration_ms(buf, meta.len())
            .ok_or_else(|| format!("Clip file {} has a corrupt WAV header.", path.display()))
            .map(Some),
        "flac" => {
            if buf.starts_with(b"fLaC") && meta.len() >= 42 {
                Ok(None)
            } else {
                Err(format!(
                    "Clip file {} has a corrupt FLAC header.",
                    path.display()
                ))
            }
        }
        "ogg" | "opus" => {
            if buf.starts_with(b"OggS") && meta.len() >= 28 {
                Ok(None)
            } else {
                Err(format!(
                    "Clip file {} has a corrupt Ogg header.",
                    path.display()
                ))
            }
        }
        "aiff" | "aif" => {
            if buf.len() >= 12
                && &buf[0..4] == b"FORM"
                && (&buf[8..12] == b"AIFF" || &buf[8..12] == b"AIFC")
            {
                Ok(None)
            } else {
                Err(format!(
                    "Clip file {} has a corrupt AIFF header.",
                    path.display()
                ))
            }
        }
        "caf" => {
            if buf.starts_with(b"caff") {
                Ok(None)
            } else {
                Err(format!(
                    "Clip file {} has a corrupt CAF header.",
                    path.display()
                ))
            }
        }
        "mp3" => {
            let valid = buf.starts_with(b"ID3")
                || (buf.len() >= 2 && buf[0] == 0xFF && (buf[1] & 0xE0) == 0xE0);
            if valid && meta.len() >= 16 {
                Ok(None)
            } else {
                Err(format!(
                    "Clip file {} has a corrupt MP3 header.",
                    path.display()
                ))
            }
        }
        "m4a" | "alac" => {
            if buf.len() >= 12 && &buf[4..8] == b"ftyp" {
                Ok(None)
            } else {
                Err(format!(
                    "Clip file {} has a corrupt MP4/ALAC header.",
                    path.display()
                ))
            }
        }
        _ => Ok(None),
    }
}

fn parse_wav_duration_ms(buf: &[u8], file_len: u64) -> Option<u64> {
    if buf.len() < 44 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut byte_rate: Option<u32> = None;
    let mut data_bytes: Option<u64> = None;
    while pos + 8 <= buf.len() {
        let id = &buf[pos..pos + 4];
        let size = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into().ok()?);
        let payload_start = pos + 8;
        if id == b"fmt " {
            if size < 16 || payload_start + 16 > buf.len() {
                return None;
            }
            byte_rate = Some(u32::from_le_bytes(
                buf[payload_start + 8..payload_start + 12].try_into().ok()?,
            ));
        } else if id == b"data" {
            let max_avail = file_len.saturating_sub(payload_start as u64);
            data_bytes = Some(u64::from(size).min(max_avail));
            break;
        }
        let step = 8usize
            .checked_add(size as usize)?
            .checked_add(size as usize & 1)?;
        pos = pos.checked_add(step)?;
    }
    let br = byte_rate.filter(|b| *b > 0)?;
    let db = data_bytes.filter(|d| *d > 0)?;
    Some(((u128::from(db) * 1_000) / u128::from(br)).max(1) as u64)
}

fn effective_pad_duration_ms(pad: &Pad, probed_ms: Option<u64>) -> Option<u64> {
    let raw_ms = pad.clip.duration_ms.or(probed_ms);
    match (pad.trim_end_ms, raw_ms) {
        (Some(end), _) => Some(end.saturating_sub(pad.trim_start_ms).max(1)),
        (None, Some(raw)) => Some(raw.saturating_sub(pad.trim_start_ms).max(1)),
        (None, None) => None,
    }
}

fn map_tint_to_ipc(tint: PadTint) -> SoundboardPadTint {
    match tint {
        PadTint::Neutral => SoundboardPadTint::Neutral,
        PadTint::Accent => SoundboardPadTint::Accent,
        PadTint::Success => SoundboardPadTint::Success,
        PadTint::Warning => SoundboardPadTint::Warning,
        PadTint::Danger => SoundboardPadTint::Danger,
        PadTint::Muted => SoundboardPadTint::Muted,
    }
}

fn map_tint_from_ipc(tint: SoundboardPadTint) -> PadTint {
    match tint {
        SoundboardPadTint::Neutral => PadTint::Neutral,
        SoundboardPadTint::Accent => PadTint::Accent,
        SoundboardPadTint::Success => PadTint::Success,
        SoundboardPadTint::Warning => PadTint::Warning,
        SoundboardPadTint::Danger => PadTint::Danger,
        SoundboardPadTint::Muted => PadTint::Muted,
    }
}

fn map_play_mode_to_ipc(mode: PlayMode) -> SoundboardPlayMode {
    match mode {
        PlayMode::OneShot => SoundboardPlayMode::OneShot,
        PlayMode::Toggle => SoundboardPlayMode::Toggle,
        PlayMode::Hold => SoundboardPlayMode::Hold,
        PlayMode::Loop => SoundboardPlayMode::Loop,
    }
}

fn map_play_mode_from_ipc(mode: SoundboardPlayMode) -> PlayMode {
    match mode {
        SoundboardPlayMode::OneShot => PlayMode::OneShot,
        SoundboardPlayMode::Toggle => PlayMode::Toggle,
        SoundboardPlayMode::Hold => PlayMode::Hold,
        SoundboardPlayMode::Loop => PlayMode::Loop,
    }
}

fn map_loudness_to_ipc(l: &LoudnessMetadata) -> SoundboardLoudness {
    SoundboardLoudness {
        duration_ms: l.duration_ms,
        integrated_lufs: l.integrated_lufs,
        max_momentary_lufs: l.max_momentary_lufs,
        true_peak_dbtp: l.true_peak_dbtp,
        basis: match l.basis {
            LoudnessBasis::Integrated => SoundboardLoudnessBasis::Integrated,
            LoudnessBasis::Momentary => SoundboardLoudnessBasis::Momentary,
            LoudnessBasis::RmsFallback => SoundboardLoudnessBasis::RmsFallback,
            LoudnessBasis::Silence => SoundboardLoudnessBasis::Silence,
        },
        target_lufs: l.target_lufs,
        ceiling_dbtp: l.ceiling_dbtp,
        computed_gain_db: l.computed_gain_db,
        gain_capped: l.gain_capped,
        ceiling_limited: l.ceiling_limited,
    }
}

fn pad_to_ipc(
    pad: &Pad,
    bank_id: &str,
    active: &[ActivePadVoice],
    unavailable: &HashMap<(String, String), String>,
    waveform: Vec<(f32, f32)>,
    now: Instant,
) -> SoundboardPad {
    let playing = active
        .iter()
        .any(|v| v.bank_id == bank_id && v.pad_id == pad.id && !v.is_finished_at(now));
    let unavailable_reason = unavailable
        .get(&(bank_id.to_owned(), pad.id.clone()))
        .cloned();
    SoundboardPad {
        id: pad.id.clone(),
        label: pad.label.clone(),
        slot: pad.slot,
        tint: pad.tint.map(map_tint_to_ipc),
        mode: map_play_mode_to_ipc(pad.mode),
        trim_start_ms: pad.trim_start_ms,
        trim_end_ms: pad.trim_end_ms,
        fade_in_ms: pad.fade_in_ms,
        fade_out_ms: pad.fade_out_ms,
        normalize: pad.normalize,
        gain_db: pad.gain_db,
        send_to_virtual_source: pad.send_to_virtual_source,
        cue_only: pad.cue_only,
        clip: SoundboardClipRef {
            path: pad.clip.path.clone(),
            storage: match pad.clip.storage {
                ClipStorage::Copied => SoundboardClipStorage::Copied,
                ClipStorage::Linked => SoundboardClipStorage::Linked,
            },
            original_name: pad.clip.original_name.clone(),
            sha256: pad.clip.sha256.clone(),
            duration_ms: pad.clip.duration_ms,
        },
        loudness: pad.loudness.as_ref().map(map_loudness_to_ipc),
        voice_fx: voice_fx::to_ipc(pad),
        waveform,
        playing,
        unavailable_reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_tiny_wav(path: &Path) {
        let mut buf = Vec::with_capacity(48);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&40u32.to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&48_000u32.to_le_bytes());
        buf.extend_from_slice(&96_000u32.to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&[0u8; 4]);
        fs::write(path, buf).unwrap();
    }

    #[test]
    fn validate_clip_source_path_enforces_home_hidden_symlinks_and_size_for_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let real_home = tmp.path().join("real_home");
        let home_link = tmp.path().join("home_link");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(real_home.join("Audio")).unwrap();
        fs::create_dir_all(real_home.join(".secret")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&real_home, &home_link).unwrap();

        let visible = real_home.join("Audio/hit.wav");
        let via_home_link = home_link.join("Audio/hit.wav");
        let hidden_file = real_home.join(".hidden.wav");
        let hidden_dir_file = real_home.join(".secret/hit.wav");
        let outside_file = outside.join("leak.wav");
        let bad_ext = real_home.join("Audio/notes.txt");
        let too_big = real_home.join("Audio/huge.wav");
        for p in [&visible, &hidden_file, &hidden_dir_file, &outside_file] {
            write_tiny_wav(p);
        }
        fs::write(&bad_ext, b"not audio").unwrap();
        let f = fs::File::create(&too_big).unwrap();
        f.set_len(MAX_AGENT_CLIP_BYTES + 1).unwrap();

        // Valid path through symlinked $HOME succeeds and canonicalizes.
        assert_eq!(
            validate_clip_source_path_in(&via_home_link, StudioCaller::Agent, Some(&home_link))
                .unwrap(),
            fs::canonicalize(&visible).unwrap()
        );

        // Relative, traversal, hidden, bad extension, directory, outside, and >50 MiB all fail.
        assert!(
            validate_clip_source_path_in(
                Path::new("Audio/hit.wav"),
                StudioCaller::Agent,
                Some(&home_link)
            )
            .is_err()
        );
        assert!(
            validate_clip_source_path_in(
                &home_link.join("Audio/../Audio/hit.wav"),
                StudioCaller::Agent,
                Some(&home_link)
            )
            .is_err()
        );
        assert!(
            validate_clip_source_path_in(&hidden_file, StudioCaller::Agent, Some(&home_link))
                .is_err()
        );
        assert!(
            validate_clip_source_path_in(&hidden_dir_file, StudioCaller::Agent, Some(&home_link))
                .is_err()
        );
        assert!(
            validate_clip_source_path_in(&outside_file, StudioCaller::Agent, Some(&home_link))
                .is_err()
        );
        assert!(
            validate_clip_source_path_in(&bad_ext, StudioCaller::Agent, Some(&home_link)).is_err()
        );
        assert!(
            validate_clip_source_path_in(
                &real_home.join("Audio"),
                StudioCaller::Agent,
                Some(&home_link)
            )
            .is_err()
        );
        assert!(
            validate_clip_source_path_in(&too_big, StudioCaller::Agent, Some(&home_link)).is_err()
        );

        // Symlink attacks: escaping $HOME, pointing into .secret, or living inside .secret.
        let escape_link = real_home.join("Audio/escape.wav");
        let into_hidden_link = real_home.join("Audio/into_hidden.wav");
        let from_hidden_link = real_home.join(".secret/alias.wav");
        std::os::unix::fs::symlink(&outside_file, &escape_link).unwrap();
        std::os::unix::fs::symlink(&hidden_dir_file, &into_hidden_link).unwrap();
        std::os::unix::fs::symlink(&visible, &from_hidden_link).unwrap();

        assert!(
            validate_clip_source_path_in(&escape_link, StudioCaller::Agent, Some(&home_link))
                .is_err()
        );
        assert!(
            validate_clip_source_path_in(&into_hidden_link, StudioCaller::Agent, Some(&home_link))
                .is_err()
        );
        assert!(
            validate_clip_source_path_in(&from_hidden_link, StudioCaller::Agent, Some(&home_link))
                .is_err()
        );
    }

    fn voice(pad_id: &str, mode: PlayMode, duration_ms: Option<u64>) -> ActivePadVoice {
        ActivePadVoice {
            bank_id: "bank-1".to_owned(),
            pad_id: pad_id.to_owned(),
            label: pad_id.to_owned(),
            mode,
            cue_only: false,
            started_at: Instant::now(),
            duration_ms,
            reported_position_ms: None,
            engine_confirmed: false,
            by: StudioCaller::User,
        }
    }

    #[test]
    fn endless_sounds_stop_when_the_last_connection_holding_a_surface_goes() {
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-sb-surfaces").start_detached();
        let svc = Service::new(nv_guard::Sentinel::new(guard), None, None);
        {
            let mut st = lock(&svc.soundboard().state);
            st.lease_active = true;
            // Two connections hold the same surface name.
            st.surface_opened("default");
            st.surface_opened("default");
            st.active_pads
                .push(voice("rain", PlayMode::Loop, Some(5_000)));
            st.active_pads.push(voice("drone", PlayMode::Toggle, None));
            st.active_pads
                .push(voice("hit", PlayMode::OneShot, Some(60_000)));
        }
        let held: HashSet<String> = HashSet::from(["default".to_owned()]);

        // One connection ends: the other still holds the surface, so nothing is stopped.
        svc.soundboard_connection_closed(&held);
        {
            let st = lock(&svc.soundboard().state);
            assert!(!st.open_surfaces.is_empty(), "the second holder is counted");
            assert_eq!(st.active_pads.len(), 3);
        }

        // The last one ends (a crash looks the same): loops and toggles stop, the one-shot plays on.
        svc.soundboard_connection_closed(&held);
        let st = lock(&svc.soundboard().state);
        assert!(st.open_surfaces.is_empty());
        let left: Vec<&str> = st.active_pads.iter().map(|v| v.pad_id.as_str()).collect();
        assert_eq!(left, ["hit"]);
    }

    /// The engine loads pads on its own time: a late "file not found" about a file that is back
    /// must not mark the pad again.
    #[test]
    fn a_late_missing_file_report_does_not_mark_a_pad_whose_file_is_back() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = norse_rustguard::GuardBuilder::new("nv-daemon-sb-late").start_detached();
        let svc = Service::new(nv_guard::Sentinel::new(guard), None, None);
        svc.configure_soundboard(SoundboardConfig {
            banks_dir: Some(tmp.path().join("sb/banks")),
            clips_dir: Some(tmp.path().join("clips")),
            idle_shutdown: std::time::Duration::from_millis(120),
        });
        let wav = tmp.path().join("hit.wav");
        write_tiny_wav(&wav);
        let r = svc.handle(Request::SoundboardImportClip {
            bank_id: "bank-1".into(),
            source_path: wav.clone(),
            pad_id: Some("hit".into()),
            slot: None,
            label: None,
            link_only: true,
            normalize: Some(false),
            by: StudioCaller::User,
        });
        assert!(matches!(r, Response::SoundboardPad { .. }), "{r:?}");
        let marked = || {
            let st = lock(&svc.soundboard().state);
            st.unavailable_pads.keys().any(|(_, pad)| pad == "hit")
        };
        let late = format!("pad \"hit\": cannot open {}: file not found", wav.display());
        svc.on_engine_soundboard_error(Some("hit".into()), late.clone());
        assert!(!marked(), "the file is there");
        fs::remove_file(&wav).unwrap();
        svc.on_engine_soundboard_error(Some("hit".into()), late);
        assert!(marked(), "the file is really missing");
    }
}
