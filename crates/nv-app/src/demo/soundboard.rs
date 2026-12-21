//! The soundboard in `--demo` (IPC v4, D17.33): plausible answers to every `Soundboard*` request,
//! so the Soundboard tab can be drawn and tested without the service. Like the service it starts
//! with an empty board and one test tone. Nothing is played, decoded or copied: an imported clip
//! is its path and a length made up from its slot, and "playing" is a start time.

use super::studio::{Handled, StudioDemo};
use nv_ipc::{
    Event, Request, Response, SoundboardActivePad, SoundboardBank, SoundboardBankExport,
    SoundboardClipInfo, SoundboardClipInfoPatch, SoundboardClipRef, SoundboardClipStorage,
    SoundboardCreditsInfo, SoundboardGeneratedSound, SoundboardImportReport, SoundboardImportSkip,
    SoundboardImportedPad, SoundboardLibraryClip, SoundboardLibraryUse, SoundboardLoudness,
    SoundboardLoudnessBasis, SoundboardPad, SoundboardPadTint, SoundboardPlayMode,
    SoundboardRecipe, SoundboardSkipReason, SoundboardStatus, SoundboardSynthParams,
    SoundboardVoiceFx, StudioCaller, StudioTransportState, VoiceFxChannel,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Banks the service keeps at most (`nv_soundboard::MAX_BANKS`).
const MAX_BANKS: usize = 8;
/// Grid slots in a bank (`nv_soundboard::MAX_PADS_PER_BANK`).
const SLOTS: u8 = 16;
/// The test tone's length (`nv_soundboard::TEST_TONE_DURATION_MS`).
const TEST_TONE_MS: u64 = 250;
/// The bus gain range the service takes, in dB.
const BUS_GAIN: (f32, f32) = (-60.0, 12.0);
/// The per-pad gain range, in dB.
const PAD_GAIN: (f32, f32) = (-24.0, 12.0);
/// Sound files the demo takes: the service's list (`is_supported_audio_ext` in `nv-daemon`).
const AUDIO: &[&str] = crate::filebrowser::SOUNDBOARD_EXTENSIONS;

/// One pad that plays.
struct Voice {
    bank_id: String,
    pad_id: String,
    label: String,
    mode: SoundboardPlayMode,
    cue_only: bool,
    duration_ms: Option<u64>,
    started: Instant,
    by: StudioCaller,
}

impl Voice {
    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// A one-shot ends by itself; the other modes play until stopped (as in the service).
    fn finished(&self) -> bool {
        self.mode == SoundboardPlayMode::OneShot
            && self.duration_ms.is_some_and(|d| self.elapsed_ms() >= d)
    }

    fn to_ipc(&self) -> SoundboardActivePad {
        let elapsed = self.elapsed_ms();
        let (position_ms, remaining_ms) = match (self.mode, self.duration_ms) {
            (SoundboardPlayMode::Loop, Some(d)) if d > 0 => (elapsed % d, None),
            (SoundboardPlayMode::OneShot, Some(d)) => (elapsed.min(d), Some(d - elapsed.min(d))),
            (_, Some(d)) if d > 0 => (elapsed % d, None),
            _ => (elapsed, None),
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

/// Synthetic 128-point min/max waveform envelope for demo soundboard pads.
fn demo_waveform(seed: u64) -> Vec<(f32, f32)> {
    (0..128)
        .map(|i| {
            let t = i as f32 / 127.0;
            let env = (t * std::f32::consts::PI).sin().powf(0.45);
            let ripple =
                0.65 + 0.35 * ((t * 14.0 + (seed as f32 * 0.7)).sin() * (t * 23.0).cos()).abs();
            let amp = (env * ripple * 0.92).clamp(0.05, 0.95);
            (-amp, amp)
        })
        .collect()
}

/// One change a pad makes to the voice effect of a channel.
#[derive(Clone, Debug)]
pub(super) struct FxSet {
    pub channel: String,
    pub effect: Option<String>,
    pub amount: Option<f32>,
    pub on: bool,
}

/// The voice effects as the pads see them (VX8). The state itself is [`super::voice_fx`]'s, the
/// same one the Live tab shows: [`super::DemoBackend`] copies it in before each request and
/// applies `changes` after it.
#[derive(Clone, Debug, Default)]
struct FxMirror {
    channels: Vec<VoiceFxChannel>,
    effects: Vec<String>,
    changes: Vec<FxSet>,
    /// A hold in progress: the pad, and what each of its channels had before.
    hold: Option<(String, Vec<FxSet>)>,
}

/// The id a pad would use for what `c` has chosen.
fn chosen(c: &VoiceFxChannel) -> Option<String> {
    c.custom.clone().or_else(|| c.effect.clone())
}

/// The demo's soundboard.
pub(super) struct SoundboardDemo {
    fx: FxMirror,
    banks: Vec<SoundboardBank>,
    status: SoundboardStatus,
    voices: Vec<Voice>,
    surfaces: BTreeSet<String>,
    recording: bool,
    /// What the person told about each sound (license, author, source, tags), by checksum.
    info: HashMap<String, SoundboardClipInfo>,
    /// The banks "written" by Export bank, by folder: the demo keeps no clip files, so an import
    /// of that folder gets the bank back from here.
    exports: HashMap<PathBuf, SoundboardBank>,
}

/// The most audio files one folder import looks at (`MAX_IMPORT_FILES` in the service).
const MAX_IMPORT_FILES: usize = 256;

impl SoundboardDemo {
    /// An empty board with one test tone (D17.33).
    pub(super) fn new() -> Self {
        let tone = SoundboardPad {
            id: "test-tone".into(),
            label: "Test Tone".into(),
            slot: Some(0),
            tint: Some(SoundboardPadTint::Accent),
            mode: SoundboardPlayMode::OneShot,
            trim_start_ms: 0,
            trim_end_ms: None,
            fade_in_ms: 5,
            fade_out_ms: 150,
            normalize: true,
            gain_db: 0.0,
            send_to_virtual_source: true,
            cue_only: false,
            clip: SoundboardClipRef {
                path: "test-tone.wav".into(),
                storage: SoundboardClipStorage::Copied,
                original_name: Some("test-tone.wav".into()),
                sha256: Some(digest_bytes(b"test-tone")),
                duration_ms: Some(TEST_TONE_MS),
            },
            loudness: Some(loudness(TEST_TONE_MS)),
            waveform: demo_waveform(1),
            playing: false,
            unavailable_reason: None,
            voice_fx: None,
        };
        SoundboardDemo {
            fx: FxMirror::default(),
            banks: vec![SoundboardBank {
                id: "default".into(),
                name: "Default".into(),
                index: 0,
                pads: vec![tone],
            }],
            status: SoundboardStatus {
                available: true,
                active_bank_id: Some("default".into()),
                ..SoundboardStatus::default()
            },
            voices: Vec::new(),
            surfaces: BTreeSet::new(),
            recording: false,
            info: HashMap::new(),
            exports: HashMap::new(),
        }
    }

    pub(super) fn set_recording(&mut self, recording: bool) {
        self.recording = recording;
    }

    pub(super) fn status(&mut self) -> SoundboardStatus {
        self.voices.retain(|v| !v.finished());
        let mut s = self.status.clone();
        s.surface_open = !self.surfaces.is_empty();
        s.lease_active = s.surface_open || !self.voices.is_empty();
        s.recording_soundboard = self.recording && s.lease_active;
        // The demo has no Norse Voice Mix source (D17.54): nothing is ever routed to it.
        s.send_to_virtual_source = false;
        s.virtual_source_active = false;
        s.active_pads = self.voices.iter().map(Voice::to_ipc).collect();
        // A voice effect pad is "playing" while its effect is on, whoever switched it on.
        for b in &self.banks {
            for p in b.pads.iter().filter(|p| self.fx_pad_on(p)) {
                s.active_pads.push(SoundboardActivePad {
                    bank_id: b.id.clone(),
                    pad_id: p.id.clone(),
                    label: p.label.clone(),
                    cue_only: false,
                    position_ms: 0,
                    duration_ms: None,
                    remaining_ms: None,
                    by: StudioCaller::User,
                });
            }
        }
        s
    }

    /// The voice effects as they are now, before a request is answered.
    pub(super) fn sync_fx(&mut self, channels: Vec<VoiceFxChannel>, effects: Vec<String>) {
        self.fx.channels = channels;
        self.fx.effects = effects;
        for p in self.banks.iter_mut().flat_map(|b| b.pads.iter_mut()) {
            if p.unavailable_reason.as_deref() == Some(nv_ipc::VOICE_FX_PAD_OFF) {
                p.unavailable_reason = None;
            }
        }
    }

    /// Voice effects are switched off (D17.58): the pads stay, unavailable, and do nothing.
    pub(super) fn fx_switched_off(&mut self) {
        self.fx = FxMirror::default();
        for p in self.banks.iter_mut().flat_map(|b| b.pads.iter_mut()) {
            if p.voice_fx.is_some() {
                p.unavailable_reason = Some(nv_ipc::VOICE_FX_PAD_OFF.into());
            }
        }
    }

    /// What the pads changed since the last call, for the shared voice effects.
    pub(super) fn take_fx_changes(&mut self) -> Vec<FxSet> {
        std::mem::take(&mut self.fx.changes)
    }

    /// Some bank has a voice effect pad.
    pub(super) fn has_fx_pads(&self) -> bool {
        self.banks
            .iter()
            .any(|b| b.pads.iter().any(|p| p.voice_fx.is_some()))
    }

    /// The channels `fx` works on that are connected now.
    fn fx_targets<'a>(
        &'a self,
        fx: &'a SoundboardVoiceFx,
    ) -> impl Iterator<Item = &'a VoiceFxChannel> {
        self.fx
            .channels
            .iter()
            .filter(|c| fx.channel.as_ref().is_none_or(|x| *x == c.channel))
    }

    /// The pad is a voice effect pad whose effect is on now, on every channel it works on.
    fn fx_pad_on(&self, p: &SoundboardPad) -> bool {
        p.voice_fx.as_ref().is_some_and(|f| {
            let mut t = self.fx_targets(f).peekable();
            t.peek().is_some() && t.all(|c| c.on && chosen(c).as_deref() == Some(&f.effect))
        })
    }

    fn fx_set(&mut self, set: FxSet) {
        if let Some(c) = self
            .fx
            .channels
            .iter_mut()
            .find(|c| c.channel == set.channel)
        {
            c.on = set.on;
            if let Some(e) = &set.effect {
                c.effect = Some(e.clone());
                c.custom = None;
            }
            if let Some(a) = set.amount {
                c.amount = a;
            }
        }
        self.fx.changes.push(set);
    }

    /// A voice effect pad was pressed.
    fn fx_press(&mut self, pad: &SoundboardPad) -> Result<Response, String> {
        let f = pad
            .voice_fx
            .clone()
            .ok_or("That pad has no voice effect.")?;
        let before: Vec<FxSet> = self
            .fx_targets(&f)
            .map(|c| FxSet {
                channel: c.channel.clone(),
                effect: chosen(c),
                amount: Some(c.amount),
                on: c.on,
            })
            .collect();
        if let Some(why) = &pad.unavailable_reason {
            return Err(why.clone());
        }
        if before.is_empty() {
            return Err(format!(
                "The voice effect pad {:?} works on a channel that is not connected now.",
                pad.label
            ));
        }
        let off = pad.mode == SoundboardPlayMode::Toggle && self.fx_pad_on(pad);
        let channels: Vec<String> = before.iter().map(|b| b.channel.clone()).collect();
        if pad.mode == SoundboardPlayMode::Hold
            && self.fx.hold.as_ref().is_none_or(|h| h.0 != pad.id)
        {
            self.fx.hold = Some((pad.id.clone(), before));
        }
        for channel in channels {
            self.fx_set(FxSet {
                channel,
                effect: (!off).then(|| f.effect.clone()),
                amount: (!off).then_some(f.amount),
                on: !off,
            });
        }
        self.status_answer()
    }

    /// Switches the effect of `pad` off on its channels.
    fn fx_off(&mut self, pad: &SoundboardPad) {
        let Some(f) = pad.voice_fx.clone() else {
            return;
        };
        let channels: Vec<String> = self.fx_targets(&f).map(|c| c.channel.clone()).collect();
        for channel in channels {
            self.fx_set(FxSet {
                channel,
                effect: None,
                amount: None,
                on: false,
            });
        }
    }

    /// Puts back what a hold found, where the person did not change it meanwhile.
    fn fx_release(&mut self, pad_id: &str) {
        let Some((_, before)) = self.fx.hold.take_if(|h| h.0 == pad_id) else {
            return;
        };
        let held = self
            .banks
            .iter()
            .flat_map(|b| b.pads.iter())
            .find(|p| p.id == pad_id)
            .and_then(|p| p.voice_fx.as_ref())
            .map(|f| f.effect.clone());
        for set in before {
            let ours = self
                .fx
                .channels
                .iter()
                .any(|c| c.channel == set.channel && c.on && chosen(c) == held);
            if ours {
                self.fx_set(set);
            }
        }
    }

    fn banks(&mut self) -> Vec<SoundboardBank> {
        self.voices.retain(|v| !v.finished());
        let fx_on: HashSet<(String, String)> = self
            .banks
            .iter()
            .flat_map(|b| b.pads.iter().map(move |p| (b, p)))
            .filter(|(_, p)| self.fx_pad_on(p))
            .map(|(b, p)| (b.id.clone(), p.id.clone()))
            .collect();
        let mut banks = self.banks.clone();
        for b in &mut banks {
            for p in &mut b.pads {
                p.playing = self
                    .voices
                    .iter()
                    .any(|v| v.bank_id == b.id && v.pad_id == p.id)
                    || fx_on.contains(&(b.id.clone(), p.id.clone()));
            }
        }
        banks
    }

    fn bank_mut(&mut self, id: &str) -> Result<&mut SoundboardBank, String> {
        self.banks
            .iter_mut()
            .find(|b| b.id == id)
            .ok_or_else(|| format!("Soundboard bank {id:?} was not found."))
    }

    /// Every sound on the banks once, with what the person told about it.
    fn library(&mut self, query: Option<&str>, tag: Option<&str>) -> Vec<SoundboardLibraryClip> {
        let mut by_key: Vec<SoundboardLibraryClip> = Vec::new();
        for b in &self.banks {
            for p in &b.pads {
                let key = p.clip.sha256.clone();
                let used = SoundboardLibraryUse {
                    bank_id: b.id.clone(),
                    pad_id: p.id.clone(),
                    label: p.label.clone(),
                };
                if let Some(c) = by_key
                    .iter_mut()
                    .find(|c| c.sha256.is_some() && c.sha256 == key)
                {
                    c.used_by.push(used);
                    continue;
                }
                by_key.push(SoundboardLibraryClip {
                    sha256: key.clone(),
                    file: p.clip.path.clone(),
                    storage: if Path::new(&p.clip.path).is_absolute() {
                        SoundboardClipStorage::Linked
                    } else {
                        SoundboardClipStorage::Copied
                    },
                    title: p
                        .clip
                        .original_name
                        .clone()
                        .unwrap_or_else(|| p.label.clone()),
                    duration_ms: p.clip.duration_ms,
                    info: key
                        .and_then(|k| self.info.get(&k).cloned())
                        .unwrap_or_default(),
                    used_by: vec![used],
                    present: clip_present(&p.clip),
                });
            }
        }
        let q = query.map(str::to_lowercase);
        by_key.retain(|c| {
            q.as_deref().is_none_or(|q| {
                let hay = [
                    Some(c.title.as_str()),
                    c.info.author.as_deref(),
                    c.info.license.as_deref(),
                ]
                .into_iter()
                .flatten()
                .map(str::to_owned)
                .chain(c.info.tags.iter().cloned())
                .chain(c.used_by.iter().map(|u| u.label.clone()));
                hay.into_iter().any(|h| h.to_lowercase().contains(q))
            }) && tag.is_none_or(|t| c.info.tags.iter().any(|x| x == t))
        });
        by_key.sort_by_key(|c| c.title.to_lowercase());
        by_key
    }

    /// The credit text for the sounds on `bank_id` (all banks when `None`).
    fn credits(&mut self, bank_id: Option<&str>) -> SoundboardCreditsInfo {
        let mut out = SoundboardCreditsInfo::default();
        let mut lines = Vec::new();
        let mut seen = HashSet::new();
        let pads: Vec<&SoundboardPad> = self
            .banks
            .iter()
            .filter(|b| bank_id.is_none_or(|id| b.id == id))
            .flat_map(|b| b.pads.iter())
            .collect();
        for p in pads {
            if let Some(k) = &p.clip.sha256
                && !seen.insert(k.clone())
            {
                continue;
            }
            let info = p
                .clip
                .sha256
                .as_ref()
                .and_then(|k| self.info.get(k))
                .cloned()
                .unwrap_or_default();
            let Some(license) = info.license.clone() else {
                out.unknown_license += 1;
                continue;
            };
            let l = license.to_lowercase();
            if l.starts_with("cc0") || l.contains("public domain") {
                out.no_credit_needed += 1;
                continue;
            }
            out.credited += 1;
            let mut line = format!(
                "\"{}\" by {} ({license})",
                p.label,
                info.author.as_deref().unwrap_or("unknown author")
            );
            if let Some(url) = &info.source_url {
                line.push_str(&format!(", {url}"));
            }
            lines.push(line);
        }
        out.text = lines.join("\n");
        out
    }

    /// The event the service sends when what the pads show changed.
    pub(super) fn changed(&mut self) -> Event {
        Event::SoundboardChanged {
            banks: self.banks(),
            status: Box::new(self.status()),
        }
    }

    fn status_answer(&mut self) -> Result<Response, String> {
        Ok(Response::SoundboardStatus {
            status: self.status(),
        })
    }
}

/// A stand-in for a SHA-256: 64 hex digits that depend on the bytes only (the demo has no hasher
/// of its own and the same file must give the same text).
fn digest_bytes(bytes: &[u8]) -> String {
    use std::hash::{Hash, Hasher};
    (0..4u8)
        .map(|round| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            round.hash(&mut h);
            bytes.hash(&mut h);
            format!("{:016x}", h.finish())
        })
        .collect()
}

/// What the loudness analysis would say about a clip of `ms`.
fn loudness(ms: u64) -> SoundboardLoudness {
    let short = ms < 1_000;
    SoundboardLoudness {
        duration_ms: ms,
        integrated_lufs: (!short).then_some(-21.0),
        max_momentary_lufs: Some(-19.5),
        true_peak_dbtp: Some(-3.0),
        basis: if short {
            SoundboardLoudnessBasis::Momentary
        } else {
            SoundboardLoudnessBasis::Integrated
        },
        target_lufs: -18.0,
        ceiling_dbtp: -1.0,
        computed_gain_db: if short { 1.5 } else { 2.0 },
        gain_capped: false,
        ceiling_limited: false,
    }
}

/// A safe id from a name: lowercase letters, digits and dashes.
fn id_from(name: &str) -> String {
    let mut id = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            id.push(c.to_ascii_lowercase());
        } else if !id.is_empty() && !id.ends_with('-') {
            id.push('-');
        }
    }
    let id = id.trim_end_matches('-').to_owned();
    if id.is_empty() { "pad".into() } else { id }
}

/// `base`, or `base-2`, `base-3` … when taken.
fn unique(base: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(base) {
        return base.to_owned();
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|c| !taken(c))
        .unwrap_or_else(|| base.to_owned())
}

/// Checks a sound file as the service would before it decodes it: present, and a kind it reads.
fn check_clip(path: &Path) -> Result<(), String> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if !AUDIO.contains(&ext.as_str()) {
        return Err(
            "Clip file must have a supported audio extension (.wav, .flac, .mp3, .ogg, .opus, \
             .aiff, .caf, .m4a)."
                .into(),
        );
    }
    if !path.is_file() {
        return Err(format!(
            "Could not access clip file {}: No such file or directory",
            path.display()
        ));
    }
    Ok(())
}

/// The clip of a file, with a length made up from the slot (the demo decodes nothing).
fn clip_of(path: &Path, slot: u8) -> SoundboardClipRef {
    SoundboardClipRef {
        path: path.display().to_string(),
        storage: SoundboardClipStorage::Copied,
        original_name: path.file_name().map(|n| n.to_string_lossy().into_owned()),
        sha256: Some(std::fs::read(path).map_or_else(
            |_| digest_bytes(path.display().to_string().as_bytes()),
            |b| digest_bytes(&b),
        )),
        duration_ms: Some(1_500 + 750 * u64::from(slot)),
    }
}

/// Whether a clip's file is still there. The demo's own clips (the test tone) are not files.
fn clip_present(clip: &SoundboardClipRef) -> bool {
    let path = Path::new(&clip.path);
    !path.is_absolute() || path.is_file()
}

/// A label from a file name: `applause_long.wav` becomes "Applause long".
fn label_from(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().replace(['_', '-'], " "))
        .unwrap_or_default();
    let stem = stem.trim();
    let mut c = stem.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => "Sound".into(),
    }
}

/// Answers the soundboard requests and passes the rest on.
pub(super) fn handle(s: &mut StudioDemo, req: Request) -> Handled {
    let recording = matches!(
        s.transport.status().state,
        StudioTransportState::Recording | StudioTransportState::Paused
    );
    let sb = &mut s.soundboard;
    Handled::Done(match req {
        Request::SoundboardList { bank_id } => {
            let mut banks = sb.banks();
            if let Some(id) = bank_id {
                banks.retain(|b| b.id == id);
            }
            Ok(Response::SoundboardList {
                banks,
                status: sb.status(),
            })
        }
        Request::SoundboardStatus => sb.status_answer(),
        Request::SoundboardCreateBank { name, id, .. } => {
            let name = name.trim().to_owned();
            if name.is_empty() {
                Err("Give the bank a name.".into())
            } else if sb.banks.len() >= MAX_BANKS {
                Err(format!(
                    "There are already {MAX_BANKS} banks. Delete one before you add another."
                ))
            } else {
                let base = id.unwrap_or_else(|| id_from(&name));
                let id = unique(&base, |c| sb.banks.iter().any(|b| b.id == c));
                let index = (0..MAX_BANKS as u8)
                    .find(|i| !sb.banks.iter().any(|b| b.index == *i))
                    .unwrap_or(0);
                let bank = SoundboardBank {
                    id,
                    name,
                    index,
                    pads: Vec::new(),
                };
                sb.banks.push(bank.clone());
                sb.banks.sort_by_key(|b| b.index);
                Ok(Response::SoundboardBank { bank })
            }
        }
        Request::SoundboardRenameBank { bank_id, name } => {
            let name = name.trim().to_owned();
            if name.is_empty() {
                Err("Give the bank a name.".into())
            } else {
                sb.bank_mut(&bank_id).map(|b| {
                    b.name = name;
                    Response::SoundboardBank { bank: b.clone() }
                })
            }
        }
        Request::SoundboardDeleteBank { bank_id } => {
            if sb.banks.len() <= 1 {
                Err("The last bank can't be deleted. Rename it or remove its pads instead.".into())
            } else if sb.banks.iter().any(|b| b.id == bank_id) {
                sb.banks.retain(|b| b.id != bank_id);
                sb.voices.retain(|v| v.bank_id != bank_id);
                if sb.status.active_bank_id.as_deref() == Some(bank_id.as_str()) {
                    sb.status.active_bank_id = sb.banks.first().map(|b| b.id.clone());
                }
                Ok(Response::SoundboardBankDeleted { bank_id })
            } else {
                Err(format!("Soundboard bank {bank_id:?} was not found."))
            }
        }
        Request::SoundboardSelectBank { bank_id } => {
            if sb.banks.iter().any(|b| b.id == bank_id) {
                sb.status.active_bank_id = Some(bank_id);
                sb.status_answer()
            } else {
                Err(format!("Soundboard bank {bank_id:?} was not found."))
            }
        }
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
            ..
        } => configure(
            sb,
            &bank_id,
            &pad_id,
            Change {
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
            },
        ),
        Request::SoundboardImportClip {
            bank_id,
            source_path,
            pad_id,
            slot,
            label,
            normalize,
            ..
        } => import(sb, &bank_id, &source_path, pad_id, slot, label, normalize),
        Request::SoundboardPutLibraryClip {
            sha256,
            bank_id,
            slot,
            ..
        } => put_library_clip(sb, &sha256, bank_id, slot),
        Request::SoundboardClearPad {
            bank_id, pad_id, ..
        } => {
            sb.voices
                .retain(|v| !(v.bank_id == bank_id && v.pad_id == pad_id));
            sb.bank_mut(&bank_id).and_then(|b| {
                let before = b.pads.len();
                b.pads.retain(|p| p.id != pad_id);
                if b.pads.len() == before {
                    Err(format!("Pad {pad_id:?} was not found in bank {bank_id:?}."))
                } else {
                    Ok(Response::SoundboardBank { bank: b.clone() })
                }
            })
        }
        Request::SoundboardConfigureVoiceFx {
            bank_id,
            pad_id,
            slot,
            label,
            tint,
            mode,
            voice_fx,
            by,
        } => configure_fx(sb, &bank_id, &pad_id, slot, label, tint, mode, voice_fx, by),
        Request::SoundboardPlay {
            bank_id,
            pad_id,
            cue_only,
            by,
        } if sb.find_fx_pad(bank_id.as_deref(), &pad_id).is_some() => {
            // A voice effect pad makes no sound: the soundboard switch and the assistant's
            // sound permission do not apply (the service uses `voice-fx-set` rules instead).
            let _ = cue_only;
            let pad = sb
                .find_fx_pad(bank_id.as_deref(), &pad_id)
                .ok_or("Pad not found.");
            match (pad, by) {
                (Ok(_), StudioCaller::Agent) if recording || sb.status.send_to_virtual_source => {
                    Err(
                        "Refused: the assistant cannot switch on or change a voice effect \
                         while a recording runs or Norse Voice Mix is on."
                            .into(),
                    )
                }
                (Ok(p), _) => sb.fx_press(&p),
                (Err(e), _) => Err(e.into()),
            }
        }
        Request::SoundboardPlay {
            bank_id,
            pad_id,
            cue_only,
            by,
        } => {
            if by == StudioCaller::Agent
                && !sb.status.allow_agent_soundboard
                && (recording || sb.status.send_to_virtual_source)
                && !cue_only
            {
                Err(
                    "Playing soundboard clips while recording or streaming requires enabling \
                     'Allow the assistant to trigger soundboard clips' in Norse Voice."
                        .into(),
                )
            } else if !sb.status.available {
                Err(sb
                    .status
                    .reason
                    .clone()
                    .unwrap_or_else(|| "Soundboard playback is switched off.".into()))
            } else {
                let r = play(sb, bank_id, &pad_id, cue_only, by);
                // Heard in the recording: the take gets a soundboard marker (its block).
                let heard = sb
                    .voices
                    .last()
                    .filter(|v| r.is_ok() && v.pad_id == pad_id && !v.cue_only)
                    .map(|v| v.label.clone());
                if let Some(label) = heard {
                    super::studio_transport::soundboard_marker(s, label, by);
                }
                r
            }
        }
        Request::SoundboardStop { pad_id, .. } => {
            sb.voices.retain(|v| v.pad_id != pad_id);
            // A voice effect pad: a hold is put back; a toggle that is on is switched off.
            if sb.fx.hold.as_ref().is_some_and(|h| h.0 == pad_id) {
                sb.fx_release(&pad_id);
            } else if let Some(p) = sb.find_fx_pad(None, &pad_id)
                && sb.fx_pad_on(&p)
            {
                sb.fx_off(&p);
            }
            sb.status_answer()
        }
        Request::SoundboardStopAll { .. } => {
            sb.voices.clear();
            // Held voice effect pads go back to what they found; a toggled effect stays.
            if let Some((id, _)) = sb.fx.hold.clone() {
                sb.fx_release(&id);
            }
            sb.status_answer()
        }
        Request::SoundboardSetLevel {
            gain_db,
            mute,
            duck,
            cue_only,
            send_to_virtual_source,
        } => {
            if let Some(g) = gain_db
                && (!g.is_finite() || !(BUS_GAIN.0..=BUS_GAIN.1).contains(&g))
            {
                Err(format!(
                    "The soundboard level must be between {} and +{} dB.",
                    BUS_GAIN.0, BUS_GAIN.1
                ))
            } else if send_to_virtual_source == Some(true) {
                // Nothing to route to in the demo: refuse, never pretend (F47).
                Err("The demo has no Norse Voice Mix source to route to.".into())
            } else {
                let st = &mut sb.status;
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
                sb.status_answer()
            }
        }
        Request::SoundboardOpenSurface { open, surface } => {
            let surface = surface.unwrap_or_else(|| "default".into());
            if open {
                sb.surfaces.insert(surface);
            } else {
                sb.surfaces.remove(&surface);
            }
            sb.status_answer()
        }
        Request::SoundboardLease { .. } => sb.status_answer(),
        Request::SoundboardRetry => {
            // As the service: the guard allows playback again, and pads whose file is back are
            // available again.
            sb.status.available = true;
            sb.status.reason = None;
            for b in &mut sb.banks {
                for p in &mut b.pads {
                    if p.unavailable_reason.is_some() && clip_present(&p.clip) {
                        p.unavailable_reason = None;
                    }
                }
            }
            sb.status_answer()
        }
        Request::SoundboardSetAllowAgent { allow } => {
            sb.status.allow_agent_soundboard = allow;
            sb.status_answer()
        }
        Request::SoundboardUndo { .. } => Err("The demo keeps no soundboard history.".into()),
        Request::SoundboardImportFolder {
            folder,
            bank_id,
            new_banks,
            max_files,
            info,
            ..
        } => import_folder(sb, &folder, bank_id, new_banks, max_files, info),
        Request::SoundboardLibraryList { query, tag } => Ok(Response::SoundboardLibrary {
            clips: sb.library(query.as_deref(), tag.as_deref()),
        }),
        Request::SoundboardSetClipInfo { sha256, info, .. } => set_clip_info(sb, &sha256, &info),
        Request::SoundboardExportBank {
            bank_id, folder, ..
        } => export_bank(sb, &bank_id, &folder),
        Request::SoundboardImportBank { folder, .. } => import_bank(sb, &folder),
        Request::SoundboardCredits { bank_id } => Ok(Response::SoundboardCredits {
            credits: sb.credits(bank_id.as_deref()),
        }),
        Request::SoundboardRecipes => Ok(Response::SoundboardRecipes {
            recipes: demo_recipes(),
        }),
        Request::SoundboardGenerateSound {
            recipe,
            params,
            bank_id,
            slot,
            library_only,
            ..
        } => generate(sb, &recipe, params, bank_id, slot, library_only),
        // The demo plays nothing: it answers with the length the sound would have.
        Request::SoundboardPreviewSound { recipe, params } => demo_recipe(&recipe, params)
            .map(|(_, _, ms, _)| Response::SoundboardPreview { duration_ms: ms }),
        other => return Handled::Pass(other),
    })
}

impl SoundboardDemo {
    /// The voice effect pad `pad_id` (of `bank_id`, else the shown bank).
    fn find_fx_pad(&self, bank_id: Option<&str>, pad_id: &str) -> Option<SoundboardPad> {
        let id = bank_id
            .map(str::to_owned)
            .or_else(|| self.status.active_bank_id.clone())
            .or_else(|| self.banks.first().map(|b| b.id.clone()))?;
        self.banks
            .iter()
            .find(|b| b.id == id)?
            .pads
            .iter()
            .find(|p| p.id == pad_id && p.voice_fx.is_some())
            .cloned()
    }
}

/// `soundboard-configure-voice-fx`: makes or changes a voice effect pad (never the assistant's).
#[allow(clippy::too_many_arguments)]
fn configure_fx(
    sb: &mut SoundboardDemo,
    bank_id: &str,
    pad_id: &str,
    slot: Option<u8>,
    label: Option<String>,
    tint: Option<SoundboardPadTint>,
    mode: Option<SoundboardPlayMode>,
    voice_fx: SoundboardVoiceFx,
    by: StudioCaller,
) -> Result<Response, String> {
    if by == StudioCaller::Agent {
        return Err("Refused: the assistant cannot create or change a voice effect pad.".into());
    }
    if let Some(m) = mode
        && !matches!(m, SoundboardPlayMode::Toggle | SoundboardPlayMode::Hold)
    {
        return Err("A voice effect pad is a toggle or a hold.".into());
    }
    if !sb.fx.effects.contains(&voice_fx.effect) {
        return Err(format!("No voice effect called {:?}.", voice_fx.effect));
    }
    let bank = sb.bank_mut(bank_id)?;
    if let Some(p) = bank.pads.iter_mut().find(|p| p.id == pad_id) {
        if p.voice_fx.is_none() {
            return Err(format!(
                "Pad {pad_id:?} has a sound. Clear it first to make it a voice effect pad."
            ));
        }
        p.voice_fx = Some(voice_fx);
        if let Some(l) = label {
            p.label = l.trim().to_owned();
        }
        if let Some(t) = tint {
            p.tint = Some(t);
        }
        if let Some(m) = mode {
            p.mode = m;
        }
        let pad = p.clone();
        return Ok(Response::SoundboardPad {
            bank_id: bank_id.to_owned(),
            pad,
        });
    }
    if bank.pads.len() >= SLOTS as usize {
        return Err("This bank is full. Remove a pad or use another bank.".into());
    }
    let taken = |s: u8| bank.pads.iter().any(|p| p.slot == Some(s));
    let slot = match slot {
        Some(s) if s < SLOTS && !taken(s) => s,
        Some(s) if s < SLOTS => return Err(format!("Pad {} is in use.", s + 1)),
        _ => (0..SLOTS)
            .find(|s| !taken(*s))
            .ok_or("This bank is full. Remove a pad or use another bank.")?,
    };
    let pad = SoundboardPad {
        id: pad_id.to_owned(),
        label: label.unwrap_or_else(|| voice_fx.effect.clone()),
        slot: Some(slot),
        tint,
        mode: mode.unwrap_or(SoundboardPlayMode::Toggle),
        trim_start_ms: 0,
        trim_end_ms: None,
        fade_in_ms: 0,
        fade_out_ms: 0,
        normalize: false,
        gain_db: 0.0,
        send_to_virtual_source: false,
        cue_only: false,
        clip: SoundboardClipRef {
            path: String::new(),
            storage: SoundboardClipStorage::Copied,
            original_name: None,
            sha256: None,
            duration_ms: None,
        },
        loudness: None,
        voice_fx: Some(voice_fx),
        waveform: Vec::new(),
        playing: false,
        unavailable_reason: None,
    };
    bank.pads.push(pad.clone());
    bank.pads.sort_by_key(|p| p.slot);
    Ok(Response::SoundboardPad {
        bank_id: bank_id.to_owned(),
        pad,
    })
}

/// What a configure request changes.
struct Change {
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
    audio_path: Option<std::path::PathBuf>,
}

fn configure(
    sb: &mut SoundboardDemo,
    bank_id: &str,
    pad_id: &str,
    c: Change,
) -> Result<Response, String> {
    if let Some(g) = c.gain_db
        && (!g.is_finite() || !(PAD_GAIN.0..=PAD_GAIN.1).contains(&g))
    {
        return Err(format!(
            "A pad's gain must be between {} and +{} dB.",
            PAD_GAIN.0, PAD_GAIN.1
        ));
    }
    if let Some(l) = &c.label
        && l.trim().is_empty()
    {
        return Err("Give the pad a name.".into());
    }
    if let Some(p) = &c.audio_path {
        check_clip(p)?;
    }
    let bank = sb.bank_mut(bank_id)?;
    let Some(pad) = bank.pads.iter_mut().find(|p| p.id == pad_id) else {
        return Err(format!("Pad {pad_id:?} was not found in bank {bank_id:?}."));
    };
    if let Some(s) = c.slot {
        pad.slot = Some(s.min(SLOTS - 1));
    }
    if let Some(l) = c.label {
        pad.label = l.trim().to_owned();
    }
    if let Some(t) = c.tint {
        pad.tint = Some(t);
    }
    if let Some(m) = c.mode {
        pad.mode = m;
    }
    let length = pad.clip.duration_ms.unwrap_or(u64::MAX);
    if let Some(t) = c.trim_start_ms {
        pad.trim_start_ms = t.min(length);
    }
    if let Some(t) = c.trim_end_ms {
        pad.trim_end_ms = Some(t.min(length).max(pad.trim_start_ms));
    }
    if let Some(f) = c.fade_in_ms {
        pad.fade_in_ms = f.min(10_000);
    }
    if let Some(f) = c.fade_out_ms {
        pad.fade_out_ms = f.min(10_000);
    }
    if let Some(n) = c.normalize {
        pad.normalize = n;
    }
    if let Some(g) = c.gain_db {
        pad.gain_db = g;
    }
    if let Some(v) = c.send_to_virtual_source {
        pad.send_to_virtual_source = v;
    }
    if let Some(q) = c.cue_only {
        pad.cue_only = q;
    }
    if let Some(p) = c.audio_path {
        let slot = pad.slot.unwrap_or(0);
        pad.clip = clip_of(&p, slot);
        pad.trim_start_ms = 0;
        pad.trim_end_ms = None;
        pad.loudness = pad.clip.duration_ms.map(loudness);
        pad.waveform = demo_waveform(u64::from(slot) + 2);
        pad.unavailable_reason = None;
    }
    Ok(Response::SoundboardPad {
        bank_id: bank_id.to_owned(),
        pad: pad.clone(),
    })
}

fn import(
    sb: &mut SoundboardDemo,
    bank_id: &str,
    path: &Path,
    pad_id: Option<String>,
    slot: Option<u8>,
    label: Option<String>,
    normalize: Option<bool>,
) -> Result<Response, String> {
    check_clip(path)?;
    let bank = sb.bank_mut(bank_id)?;
    let taken = |s: u8| bank.pads.iter().any(|p| p.slot == Some(s));
    let slot = match slot {
        Some(s) if s < SLOTS && !taken(s) => s,
        Some(s) if s < SLOTS => {
            return Err(format!(
                "Pad {} already has a sound. Replace its clip instead.",
                s + 1
            ));
        }
        _ => (0..SLOTS)
            .find(|s| !taken(*s))
            .ok_or("This bank is full. Remove a pad or use another bank.")?,
    };
    let label = label.unwrap_or_else(|| label_from(path));
    let base = pad_id.unwrap_or_else(|| id_from(&label));
    let id = unique(&base, |c| bank.pads.iter().any(|p| p.id == c));
    let clip = clip_of(path, slot);
    let pad = SoundboardPad {
        id,
        label,
        slot: Some(slot),
        tint: None,
        mode: SoundboardPlayMode::OneShot,
        trim_start_ms: 0,
        trim_end_ms: None,
        fade_in_ms: 5,
        fade_out_ms: 150,
        normalize: normalize.unwrap_or(true),
        gain_db: 0.0,
        send_to_virtual_source: true,
        cue_only: false,
        loudness: clip.duration_ms.map(loudness),
        waveform: demo_waveform(u64::from(slot) + 2),
        clip,
        playing: false,
        unavailable_reason: None,
        voice_fx: None,
    };
    bank.pads.push(pad.clone());
    bank.pads.sort_by_key(|p| p.slot);
    Ok(Response::SoundboardPad {
        bank_id: bank_id.to_owned(),
        pad,
    })
}

/// The generator's recipes as the service lists them (D17.44): id, name, description, default,
/// shortest and longest length in ms, what brightness does. The demo makes no audio.
const DEMO_RECIPES: &[(&str, &str, &str, u32, u32, u32, &str)] = &[
    (
        "censor-beep",
        "Censor beep",
        "A steady 1 kHz bleep to cover a word.",
        1_000,
        100,
        10_000,
        "adds harmonics (a harder beep)",
    ),
    (
        "countdown",
        "Countdown",
        "Three short pips and a long one: 3, 2, 1, go.",
        3_600,
        1_200,
        7_200,
        "adds harmonics to the pips",
    ),
    (
        "ding",
        "Ding",
        "One bell-like ding.",
        1_500,
        300,
        5_000,
        "makes the upper bell tones stronger",
    ),
    (
        "swoosh",
        "Swoosh",
        "Filtered noise that sweeps up and down, left to right.",
        700,
        200,
        3_000,
        "sweeps higher",
    ),
    (
        "riser",
        "Riser",
        "Rising noise and tone that build up to a moment.",
        3_000,
        1_000,
        10_000,
        "rises to a higher, airier top",
    ),
    (
        "drum-hit",
        "Drum hit",
        "A deep drum hit with a pitch drop.",
        500,
        150,
        2_000,
        "adds a sharper click at the start",
    ),
    (
        "rimshot",
        "Rimshot",
        "Ba-dum-tss: two drum hits and a cymbal, after a joke.",
        1_600,
        1_000,
        3_000,
        "makes the cymbal brighter",
    ),
    (
        "wrong-buzzer",
        "Wrong buzzer",
        "A harsh two-part buzz for a wrong answer.",
        800,
        300,
        3_000,
        "makes the buzz harsher",
    ),
    (
        "correct-chime",
        "Correct chime",
        "Two rising chime notes for a right answer.",
        900,
        400,
        3_000,
        "adds overtones to the notes",
    ),
    (
        "laser",
        "Laser zap",
        "A falling sci-fi zap.",
        400,
        100,
        2_000,
        "adds harmonics (a buzzier zap)",
    ),
    (
        "pop",
        "Pop",
        "A short, round pop.",
        120,
        40,
        500,
        "adds a click to the start",
    ),
    (
        "radio-static",
        "Radio static",
        "Crackling radio noise.",
        2_000,
        300,
        10_000,
        "opens up the noise band",
    ),
    (
        "applause",
        "Applause (synthetic)",
        "Many short filtered claps. Like applause, but never a real audience.",
        4_000,
        1_000,
        10_000,
        "makes the claps sharper",
    ),
];

fn demo_recipes() -> Vec<SoundboardRecipe> {
    DEMO_RECIPES
        .iter()
        .map(
            |&(id, name, description, def, min, max, does)| SoundboardRecipe {
                id: id.into(),
                name: name.into(),
                description: description.into(),
                default_length_ms: def,
                min_length_ms: min,
                max_length_ms: max,
                min_pitch: -12.0,
                max_pitch: 12.0,
                brightness_does: does.into(),
            },
        )
        .collect()
}

/// The recipe and the length a generator request asks for, checked as the service checks them.
fn demo_recipe(
    recipe: &str,
    params: SoundboardSynthParams,
) -> Result<(&'static str, &'static str, u64, SoundboardSynthParams), String> {
    let id = recipe.trim().to_ascii_lowercase().replace(['_', ' '], "-");
    let &(id, name, _, def, min, max, _) = DEMO_RECIPES
        .iter()
        .find(|r| r.0 == id)
        .ok_or_else(|| format!("Unknown recipe {recipe:?}."))?;
    let length = params.length_ms.unwrap_or(def);
    if !(min..=max).contains(&length) {
        return Err(format!(
            "The length of {name} must be {min} to {max} ms (got {length})."
        ));
    }
    let pitch = params.pitch.unwrap_or(0.0);
    if !(-12.0..=12.0).contains(&pitch) {
        return Err(format!("Pitch must be -12 to 12 semitones (got {pitch})."));
    }
    let brightness = params.brightness.unwrap_or(50.0);
    if !(0.0..=100.0).contains(&brightness) {
        return Err(format!("Brightness must be 0 to 100 (got {brightness})."));
    }
    let used = SoundboardSynthParams {
        length_ms: Some(length),
        pitch: Some(pitch),
        brightness: Some(brightness),
    };
    Ok((id, name, u64::from(length), used))
}

/// "Add to pad" / "Add to library" from the generator: a pad like an import (the demo makes no
/// file), with the generator's license on the sound.
fn generate(
    sb: &mut SoundboardDemo,
    recipe: &str,
    params: SoundboardSynthParams,
    bank_id: Option<String>,
    slot: Option<u8>,
    library_only: bool,
) -> Result<Response, String> {
    let (id, name, ms, used) = demo_recipe(recipe, params)?;
    let sha256 = digest_bytes(format!("{id} {used:?}").as_bytes());
    let info = SoundboardClipInfo {
        license: Some("CC0, generated with Norse Voice".into()),
        author: Some("Norse Voice".into()),
        source_url: None,
        tags: vec!["generated".into(), id.into()],
    };
    let file = format!("{}.wav", &sha256[..16]);
    let sound = SoundboardGeneratedSound {
        sha256: sha256.clone(),
        title: name.into(),
        recipe: id.into(),
        file: file.clone(),
        duration_ms: ms,
        params: used,
        info: info.clone(),
    };
    if library_only {
        return Ok(Response::SoundboardGenerated {
            sound,
            bank_id: None,
            pad: None,
        });
    }
    let bank_id = bank_id
        .or_else(|| sb.status.active_bank_id.clone())
        .or_else(|| sb.banks.first().map(|b| b.id.clone()))
        .ok_or("There is no soundboard bank to put the sound on.")?;
    sb.info.insert(sha256.clone(), info);
    let bank = sb.bank_mut(&bank_id)?;
    let taken = |s: u8| bank.pads.iter().any(|p| p.slot == Some(s));
    let slot = match slot {
        Some(s) if s < SLOTS && !taken(s) => s,
        Some(s) => {
            return Err(format!(
                "Slot {s} of bank {bank_id:?} is not empty. Choose an empty slot."
            ));
        }
        None => (0..SLOTS)
            .find(|s| !taken(*s))
            .ok_or("This bank is full. Remove a pad or use another bank.")?,
    };
    let pad_id = unique(&id_from(name), |c| bank.pads.iter().any(|p| p.id == c));
    let pad = SoundboardPad {
        id: pad_id,
        label: name.into(),
        slot: Some(slot),
        tint: None,
        mode: SoundboardPlayMode::OneShot,
        trim_start_ms: 0,
        trim_end_ms: None,
        fade_in_ms: 5,
        fade_out_ms: 150,
        normalize: true,
        gain_db: 0.0,
        send_to_virtual_source: true,
        cue_only: false,
        loudness: Some(loudness(ms)),
        waveform: demo_waveform(u64::from(slot) + 7),
        clip: SoundboardClipRef {
            path: format!("clips/{file}"),
            storage: SoundboardClipStorage::Copied,
            original_name: Some(format!("{name}.wav")),
            sha256: Some(sha256),
            duration_ms: Some(ms),
        },
        playing: false,
        unavailable_reason: None,
        voice_fx: None,
    };
    bank.pads.push(pad.clone());
    bank.pads.sort_by_key(|p| p.slot);
    Ok(Response::SoundboardGenerated {
        sound,
        bank_id: Some(bank_id),
        pad: Some(Box::new(pad)),
    })
}

/// "Put on pad": a sound the demo board already has (found by its SHA-256, as the service does)
/// on an empty slot. The info is kept per sound, so it comes along. A pad that is there stays.
fn put_library_clip(
    sb: &mut SoundboardDemo,
    sha256: &str,
    bank_id: Option<String>,
    slot: Option<u8>,
) -> Result<Response, String> {
    let source = sb
        .banks
        .iter()
        .flat_map(|b| b.pads.iter())
        .find(|p| p.clip.sha256.as_deref() == Some(sha256))
        .cloned()
        .ok_or("No sound with that SHA-256 is in the library.")?;
    let bank_id = bank_id
        .or_else(|| sb.status.active_bank_id.clone())
        .or_else(|| sb.banks.first().map(|b| b.id.clone()))
        .ok_or("There is no soundboard bank to put the sound on.")?;
    let bank = sb.bank_mut(&bank_id)?;
    let taken = |s: u8| bank.pads.iter().any(|p| p.slot == Some(s));
    let slot = match slot {
        Some(s) if s < SLOTS && !taken(s) => s,
        Some(s) => {
            return Err(format!(
                "Slot {s} of bank {bank_id:?} is not empty. Choose an empty slot."
            ));
        }
        None => (0..SLOTS)
            .find(|s| !taken(*s))
            .ok_or("This bank is full. Remove a pad or use another bank.")?,
    };
    let id = unique(&id_from(&source.label), |c| {
        bank.pads.iter().any(|p| p.id == c)
    });
    let pad = SoundboardPad {
        id,
        slot: Some(slot),
        playing: false,
        unavailable_reason: None,
        voice_fx: None,
        ..source
    };
    bank.pads.push(pad.clone());
    bank.pads.sort_by_key(|p| p.slot);
    Ok(Response::SoundboardPad { bank_id, pad })
}

fn play(
    sb: &mut SoundboardDemo,
    bank_id: Option<String>,
    pad_id: &str,
    cue_only: bool,
    by: StudioCaller,
) -> Result<Response, String> {
    let bank_id = bank_id
        .or_else(|| sb.status.active_bank_id.clone())
        .or_else(|| sb.banks.first().map(|b| b.id.clone()))
        .ok_or("No soundboard bank is available.")?;
    let bank = sb.bank_mut(&bank_id)?;
    let Some(pad) = bank.pads.iter().find(|p| p.id == pad_id).cloned() else {
        return Err(format!("Pad {pad_id:?} was not found in bank {bank_id:?}."));
    };
    sb.voices.retain(|v| !v.finished());
    let playing = sb
        .voices
        .iter()
        .position(|v| v.bank_id == bank_id && v.pad_id == pad.id);
    if pad.mode == SoundboardPlayMode::Toggle
        && let Some(i) = playing
    {
        sb.voices.remove(i);
        return sb.status_answer();
    }
    if let Some(i) = playing {
        sb.voices.remove(i);
    }
    // A file that is gone marks the pad; it does not count against the guard (F39).
    if !clip_present(&pad.clip) {
        let why = format!(
            "The sound file for {:?} is missing. Add the sound again or clear the pad.",
            pad.label
        );
        if let Some(p) = sb
            .bank_mut(&bank_id)?
            .pads
            .iter_mut()
            .find(|p| p.id == pad_id)
        {
            p.unavailable_reason = Some(why.clone());
        }
        return Err(why);
    }
    let length = pad.clip.duration_ms;
    let duration_ms = length.map(|l| {
        pad.trim_end_ms
            .unwrap_or(l)
            .min(l)
            .saturating_sub(pad.trim_start_ms)
    });
    sb.status.active_bank_id = Some(bank_id.clone());
    sb.voices.push(Voice {
        bank_id,
        pad_id: pad.id,
        label: pad.label,
        mode: pad.mode,
        cue_only: cue_only || pad.cue_only || sb.status.cue_only,
        duration_ms,
        started: Instant::now(),
        by,
    });
    sb.status_answer()
}

/// The audio files under `dir`, in path order: hidden names and links are left out. Also how
/// many other files there were.
fn walk(dir: &Path, files: &mut Vec<PathBuf>, other: &mut u32) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(t) = e.file_type() else { continue };
        if name.starts_with('.') || t.is_symlink() {
            continue;
        }
        let path = e.path();
        if t.is_dir() {
            walk(&path, files, other);
        } else {
            let ext = path
                .extension()
                .map(|x| x.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if AUDIO.contains(&ext.as_str()) {
                files.push(path);
            } else {
                *other += 1;
            }
        }
    }
}

/// A name for a new bank made by an import: "Imported", "Imported 2" ...
fn new_bank(sb: &mut SoundboardDemo, name: &str) -> Option<String> {
    if sb.banks.len() >= MAX_BANKS {
        return None;
    }
    let mut n = 1;
    let shown = loop {
        let c = if n == 1 {
            name.to_owned()
        } else {
            format!("{name} {n}")
        };
        if !sb.banks.iter().any(|b| b.name == c) {
            break c;
        }
        n += 1;
    };
    let id = unique(&id_from(&shown), |c| sb.banks.iter().any(|b| b.id == c));
    let index = (0..MAX_BANKS as u8)
        .find(|i| !sb.banks.iter().any(|b| b.index == *i))
        .unwrap_or(0);
    sb.banks.push(SoundboardBank {
        id: id.clone(),
        name: shown,
        index,
        pads: Vec::new(),
    });
    sb.banks.sort_by_key(|b| b.index);
    Some(id)
}

fn import_folder(
    sb: &mut SoundboardDemo,
    folder: &Path,
    bank_id: Option<String>,
    new_banks: bool,
    max_files: Option<u32>,
    info: Option<SoundboardClipInfoPatch>,
) -> Result<Response, String> {
    if !folder.is_absolute() || !folder.is_dir() {
        return Err(format!(
            "Could not read the folder {}: it is not a folder.",
            folder.display()
        ));
    }
    let mut files = Vec::new();
    let mut other = 0;
    walk(folder, &mut files, &mut other);
    let cap = (max_files.unwrap_or(MAX_IMPORT_FILES as u32) as usize).clamp(1, MAX_IMPORT_FILES);
    let over_limit = files.len().saturating_sub(cap) as u32;
    files.truncate(cap);
    let mut target = bank_id
        .or_else(|| sb.status.active_bank_id.clone())
        .or_else(|| sb.banks.first().map(|b| b.id.clone()))
        .ok_or("No soundboard bank is available.")?;
    sb.bank_mut(&target)?;
    let mut report = SoundboardImportReport {
        found: files.len() as u32,
        over_limit,
        ignored_non_audio: other,
        ..SoundboardImportReport::default()
    };
    let mut seen: HashSet<String> = HashSet::new();
    for f in files {
        let name = f.strip_prefix(folder).unwrap_or(&f).display().to_string();
        let skip = |reason, detail: Option<String>| SoundboardImportSkip {
            name: name.clone(),
            reason,
            detail,
        };
        let sha = clip_of(&f, 0).sha256.unwrap_or_default();
        if !seen.insert(sha.clone()) {
            report
                .skipped
                .push(skip(SoundboardSkipReason::Duplicate, None));
            continue;
        }
        if sb
            .banks
            .iter()
            .flat_map(|b| b.pads.iter())
            .any(|p| p.clip.sha256.as_deref() == Some(sha.as_str()))
        {
            report
                .skipped
                .push(skip(SoundboardSkipReason::AlreadyOnBoard, None));
            continue;
        }
        let free = |sb: &SoundboardDemo, id: &str| {
            sb.banks
                .iter()
                .find(|b| b.id == id)
                .and_then(|b| (0..SLOTS).find(|s| !b.pads.iter().any(|p| p.slot == Some(*s))))
        };
        let mut slot = free(sb, &target);
        if slot.is_none()
            && new_banks
            && let Some(id) = new_bank(sb, "Imported")
        {
            report.banks_created.push(id.clone());
            target = id;
            slot = free(sb, &target);
        }
        let Some(slot) = slot else {
            report
                .skipped
                .push(skip(SoundboardSkipReason::NoRoom, None));
            continue;
        };
        match import(sb, &target, &f, None, Some(slot), None, None) {
            Ok(Response::SoundboardPad { pad, .. }) => {
                if let Some(patch) = &info {
                    let mut i = sb.info.get(&sha).cloned().unwrap_or_default();
                    apply_patch(&mut i, patch)?;
                    sb.info.insert(sha.clone(), i);
                }
                report.added += 1;
                if !report.banks_touched.contains(&target) {
                    report.banks_touched.push(target.clone());
                }
                report.added_pads.push(SoundboardImportedPad {
                    bank_id: target.clone(),
                    pad_id: pad.id,
                    label: pad.label,
                    slot,
                });
            }
            Ok(_) => {}
            Err(why) => report
                .skipped
                .push(skip(SoundboardSkipReason::Unreadable, Some(why))),
        }
    }
    Ok(Response::SoundboardImportReport { report })
}

/// Applies a patch as the service does: empty text clears, tags are lowercase, a link is http(s).
fn apply_patch(info: &mut SoundboardClipInfo, p: &SoundboardClipInfoPatch) -> Result<(), String> {
    let text = |v: &Option<String>| v.as_ref().map(|t| t.trim().to_owned());
    if let Some(u) = text(&p.source_url)
        && !u.is_empty()
        && !(u.starts_with("http://") || u.starts_with("https://"))
    {
        return Err("The source link must start with http:// or https://.".into());
    }
    let or_clear = |t: String| (!t.is_empty()).then_some(t);
    if let Some(v) = text(&p.license) {
        info.license = or_clear(v);
    }
    if let Some(v) = text(&p.author) {
        info.author = or_clear(v);
    }
    if let Some(v) = text(&p.source_url) {
        info.source_url = or_clear(v);
    }
    if let Some(tags) = &p.tags {
        let mut out: Vec<String> = Vec::new();
        for t in tags {
            let t = t.trim().to_lowercase();
            if !t.is_empty() && !out.contains(&t) {
                out.push(t);
            }
        }
        info.tags = out;
    }
    Ok(())
}

fn set_clip_info(
    sb: &mut SoundboardDemo,
    sha: &str,
    patch: &SoundboardClipInfoPatch,
) -> Result<Response, String> {
    if !sb
        .banks
        .iter()
        .flat_map(|b| b.pads.iter())
        .any(|p| p.clip.sha256.as_deref() == Some(sha))
    {
        return Err("No sound with that checksum is on a pad.".into());
    }
    let mut info = sb.info.get(sha).cloned().unwrap_or_default();
    apply_patch(&mut info, patch)?;
    sb.info.insert(sha.to_owned(), info);
    let clips = sb
        .library(None, None)
        .into_iter()
        .filter(|c| c.sha256.as_deref() == Some(sha))
        .collect();
    Ok(Response::SoundboardLibrary { clips })
}

fn export_bank(sb: &mut SoundboardDemo, bank_id: &str, folder: &Path) -> Result<Response, String> {
    let bank = sb.bank_mut(bank_id)?.clone();
    if !folder.is_absolute() {
        return Err("The folder must be an absolute path.".into());
    }
    if folder.exists()
        && std::fs::read_dir(folder)
            .map(|mut r| r.next().is_some())
            .unwrap_or(true)
    {
        return Err(format!(
            "The folder {} is not new or empty. Choose a new folder.",
            folder.display()
        ));
    }
    std::fs::create_dir_all(folder.join("clips"))
        .map_err(|e| format!("Could not make the folder {}: {e}", folder.display()))?;
    std::fs::write(
        folder.join("bank.toml"),
        format!("# Demo export\nname = {:?}\n", bank.name),
    )
    .map_err(|e| format!("Could not write bank.toml: {e}"))?;
    let clips = bank
        .pads
        .iter()
        .filter_map(|p| p.clip.sha256.clone())
        .collect::<HashSet<_>>()
        .len() as u32;
    let pads = bank.pads.len() as u32;
    sb.exports.insert(folder.to_path_buf(), bank);
    Ok(Response::SoundboardBankExport {
        export: SoundboardBankExport {
            bank_id: bank_id.to_owned(),
            folder: folder.to_path_buf(),
            pads,
            clips,
            skipped: Vec::new(),
        },
    })
}

fn import_bank(sb: &mut SoundboardDemo, folder: &Path) -> Result<Response, String> {
    if !folder.join("bank.toml").is_file() {
        return Err(format!(
            "The folder {} has no bank.toml. Choose a folder that Export bank made.",
            folder.display()
        ));
    }
    let Some(src) = sb.exports.get(folder).cloned() else {
        return Err("The bank.toml in that folder could not be read.".into());
    };
    let id = new_bank(sb, &src.name)
        .ok_or_else(|| format!("There are already {MAX_BANKS} banks. Delete one first."))?;
    let bank = sb.bank_mut(&id)?;
    bank.pads = src.pads.clone();
    let report = SoundboardImportReport {
        found: src.pads.len() as u32,
        added: src.pads.len() as u32,
        added_pads: src
            .pads
            .iter()
            .map(|p| SoundboardImportedPad {
                bank_id: id.clone(),
                pad_id: p.id.clone(),
                label: p.label.clone(),
                slot: p.slot.unwrap_or(0),
            })
            .collect(),
        banks_touched: vec![id.clone()],
        banks_created: vec![id],
        routed_to_virtual_source: src
            .pads
            .iter()
            .filter(|p| p.send_to_virtual_source)
            .map(|p| p.label.clone())
            .collect(),
        ..SoundboardImportReport::default()
    };
    Ok(Response::SoundboardImportReport { report })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_safe_and_unique() {
        assert_eq!(id_from("Intro theme!"), "intro-theme");
        assert_eq!(id_from("  "), "pad");
        assert_eq!(unique("a", |c| c == "a" || c == "a-2"), "a-3");
        assert_eq!(
            label_from(Path::new("/x/applause_long.wav")),
            "Applause long"
        );
    }

    #[test]
    fn a_one_shot_ends_and_a_loop_does_not() {
        let mut sb = SoundboardDemo::new();
        let mut v = Voice {
            bank_id: "default".into(),
            pad_id: "test-tone".into(),
            label: "Test Tone".into(),
            mode: SoundboardPlayMode::OneShot,
            cue_only: false,
            duration_ms: Some(0),
            started: Instant::now(),
            by: StudioCaller::User,
        };
        assert!(v.finished());
        v.mode = SoundboardPlayMode::Loop;
        assert!(!v.finished());
        sb.voices.push(v);
        assert_eq!(sb.status().active_pads.len(), 1);
    }
}

#[cfg(test)]
mod service_parity_tests {
    use super::*;

    #[test]
    fn the_demo_takes_the_services_sound_files_and_never_pretends_to_stream() {
        // `is_supported_audio_ext` in the service: m4a and alac yes, oga, aac and w64 no.
        for ok in ["a.m4a", "a.ALAC", "a.bwf"] {
            assert!(
                AUDIO.contains(
                    &Path::new(ok)
                        .extension()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .to_lowercase()
                        .as_str()
                ),
                "{ok}"
            );
        }
        for no in ["oga", "aac", "w64", "rf64"] {
            assert!(!AUDIO.contains(&no), "{no}");
        }
        let mut sb = SoundboardDemo::new();
        sb.status.send_to_virtual_source = false;
        let s = sb.status();
        assert!(!s.virtual_source_active && !s.send_to_virtual_source);
    }
}
