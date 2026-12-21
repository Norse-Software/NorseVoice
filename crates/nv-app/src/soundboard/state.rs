//! What the Soundboard tab knows: the banks and the status from the service (IPC v4, D17.33), and
//! what only this window chose (the bank shown, the selected slot, the own window, an open file
//! browser). [`SbAction`] is what the tab asks for; [`SoundboardView::requests_for`] turns it into
//! requests in one place, [`SoundboardView::apply`] and [`SoundboardView::on_event`] take the
//! answers and events back.
//!
//! Playing pads move on by themselves between two statuses: the position is the service's plus
//! the time since the status came ([`SoundboardView::position_ms`]). A one-shot that has run out
//! is dropped here at once; the service says it is done with a `SoundboardPadFinished` event.
//! The bank shown follows the service's active bank when that changes (the assistant or a key
//! picked another one), so the window and the service never drift apart.

use super::generate::GenerateView;
use super::library::LibraryView;
use super::report::ReportCard;
use crate::filebrowser::FileBrowser;
use nv_ipc::{
    Event, Request, Response, SoundboardActivePad, SoundboardBank, SoundboardClipInfoPatch,
    SoundboardPad, SoundboardPadTint, SoundboardPlayMode, SoundboardStatus, SoundboardSynthParams,
    SoundboardVoiceFx, StudioCaller, VoiceFxEffectInfo,
};
use std::fmt;
use std::path::PathBuf;

/// Grid slots in a bank (`nv_soundboard::MAX_PADS_PER_BANK`): four rows of four.
pub const SLOTS: u8 = 16;
/// Pads in a row.
pub const COLUMNS: usize = 4;
/// Banks the service keeps at most (`nv_soundboard::MAX_BANKS`).
pub const MAX_BANKS: usize = 8;
/// The soundboard level the service takes, in dB.
pub const BUS_GAIN: (f32, f32) = (-60.0, 12.0);
/// A pad's own gain, in dB (`nv_soundboard::MIN_MANUAL_GAIN_DB` to `MAX_MANUAL_GAIN_DB`).
pub const PAD_GAIN: (f32, f32) = (-24.0, 12.0);
/// The longest fade, in milliseconds (`nv_soundboard::MAX_FADE_MS`).
pub const MAX_FADE_MS: u64 = 10_000;
/// How often a playing pad's progress is drawn, in seconds (research 07, 9.2: 30 Hz bars).
pub const PROGRESS_INTERVAL: f64 = 1.0 / 30.0;
/// Names of the service's surfaces (`SoundboardOpenSurface`).
pub const SURFACE_TAB: &str = "tab";
/// See [`SURFACE_TAB`].
pub const SURFACE_POPOUT: &str = "popout";

/// What changes on a pad; `None` leaves a field as it is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PadChange {
    pub pad_id: String,
    pub label: Option<String>,
    pub tint: Option<SoundboardPadTint>,
    pub mode: Option<SoundboardPlayMode>,
    pub trim_start_ms: Option<u64>,
    pub trim_end_ms: Option<u64>,
    pub fade_in_ms: Option<u64>,
    pub fade_out_ms: Option<u64>,
    pub normalize: Option<bool>,
    pub gain_db: Option<f32>,
    pub cue_only: Option<bool>,
}

impl PadChange {
    /// A change of nothing yet on `pad_id`.
    pub fn of(pad_id: &str) -> Self {
        PadChange {
            pad_id: pad_id.to_owned(),
            ..PadChange::default()
        }
    }
}

/// A voice effect pad to make or change (VX8): the whole of what it does, as the editor shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct FxChange {
    /// The pad to change; `None` makes a new one in `slot`.
    pub pad_id: Option<String>,
    /// The slot of a new pad.
    pub slot: Option<u8>,
    /// A new name (a new pad is named after its effect).
    pub label: Option<String>,
    /// Toggle or Hold.
    pub mode: SoundboardPlayMode,
    /// The effect, its amount and its channel.
    pub voice_fx: SoundboardVoiceFx,
}

/// The two modes of a voice effect pad, in their order.
pub const FX_MODES: [SoundboardPlayMode; 2] =
    [SoundboardPlayMode::Toggle, SoundboardPlayMode::Hold];

/// What the editor of a voice effect pad offers, as the service last said: the effects (names and
/// descriptions from `voice-fx-list`) and the mixer channels (from `voice-fx-status`).
///
/// This is a small seam: when the Live tab's model (VX4) is merged it can feed the same two
/// lists, and this struct goes away.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FxChoices {
    /// The service has voice effects switched on (D17.58). Off: no pad can be made or changed,
    /// and nothing is read.
    pub enabled: bool,
    /// The ready-made and saved effects.
    pub effects: Vec<VoiceFxEffectInfo>,
    /// The mixer channels that shape sound now: id and label.
    pub channels: Vec<(String, String)>,
    /// Both lists were read since the tab opened.
    pub loaded: bool,
    /// The tab (re)opened: read them again when the editor shows.
    pub stale: bool,
}

impl FxChoices {
    /// The effect with this id.
    pub fn effect(&self, id: &str) -> Option<&VoiceFxEffectInfo> {
        self.effects.iter().find(|e| e.id == id)
    }

    /// An effect's name for the pad; the id when the list has not come.
    pub fn name_of(&self, id: &str) -> String {
        self.effect(id)
            .map_or_else(|| id.to_owned(), |e| e.name.clone())
    }

    /// A channel's label for the pad; the id when it is not connected now.
    pub fn channel_label(&self, id: &str) -> String {
        self.channels
            .iter()
            .find(|(c, _)| c == id)
            .map_or_else(|| id.to_owned(), |(_, l)| l.clone())
    }
}

/// What changes on the soundboard's bus; `None` leaves it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LevelChange {
    pub gain_db: Option<f32>,
    pub mute: Option<bool>,
    pub duck: Option<bool>,
    pub cue_only: Option<bool>,
}

/// What the tab asks the service for.
#[derive(Clone, Debug, PartialEq)]
pub enum SbAction {
    /// Show this bank (and make it the service's active one).
    SelectBank(String),
    CreateBank(String),
    RenameBank {
        bank_id: String,
        name: String,
    },
    DeleteBank(String),
    /// Play a pad of the shown bank; `cue_only` plays it in the headphones only.
    Play {
        pad_id: String,
        cue_only: bool,
    },
    Stop(String),
    StopAll,
    Configure(PadChange),
    /// Make or change a voice effect pad (VX8).
    VoiceFx(FxChange),
    /// Read the effects and the channels the voice effect editor offers.
    FxRefresh,
    /// Import a sound file into an empty slot of the shown bank.
    Import {
        path: PathBuf,
        slot: u8,
    },
    /// Give a pad another sound file.
    Replace {
        pad_id: String,
        path: PathBuf,
    },
    Remove(String),
    Level(LevelChange),
    /// "Allow the assistant to trigger soundboard clips" (D17.33, off by default).
    AllowAssistant(bool),
    /// "Try again": the guard switched the soundboard off; ask the service to switch it on.
    Retry,
    /// "Add a folder…": every sound file in the folder and its folders, onto free pads (and, with
    /// `new_banks`, new banks for the rest).
    ImportFolder {
        folder: PathBuf,
        new_banks: bool,
    },
    /// Read the library again, for what is typed and chosen in the sheet.
    LibraryRefresh,
    /// "Put on pad": a library sound on the empty `slot` of the shown bank (default: the
    /// selected empty pad, else the first empty one).
    LibraryPutOn {
        key: String,
        slot: Option<u8>,
    },
    /// "Listen": a pad that has the sound, in the headphones only.
    LibraryListen {
        bank_id: String,
        pad_id: String,
    },
    /// "Save info": license, author, source and tags of a sound.
    SetClipInfo {
        sha256: String,
        info: SoundboardClipInfoPatch,
    },
    /// "Copy credits": the credit text for every bank, onto the clipboard.
    CopyCredits,
    /// "Export bank…": the bank as a folder.
    ExportBank {
        bank_id: String,
        folder: PathBuf,
    },
    /// "Import bank…": a bank folder as a new bank.
    ImportBank {
        folder: PathBuf,
    },
    /// Read the recipes of "Generate a sound…".
    GenerateRecipes,
    /// "Preview": a generated sound in the headphones only, nothing stored.
    GeneratePreview {
        recipe: String,
        params: SoundboardSynthParams,
    },
    /// "Add to pad" (the empty `slot` of the shown bank, default the first empty one) or "Add to
    /// library" (`library_only`): a generated sound, stored like an import.
    Generate {
        recipe: String,
        params: SoundboardSynthParams,
        slot: Option<u8>,
        library_only: bool,
    },
    /// Read the banks and the status (the pad row or the mixer strip in the Recording studio
    /// shows the soundboard before the tab has been opened).
    Load,
    /// The tab or the own window opened or closed (the service keeps a playback-only lease).
    Surface {
        surface: &'static str,
        open: bool,
    },
}

impl SbAction {
    /// What it was doing, for "Couldn't …" when it is refused.
    pub fn doing(&self) -> String {
        match self {
            SbAction::SelectBank(_) => "switch banks".into(),
            SbAction::CreateBank(_) => "add the bank".into(),
            SbAction::RenameBank { .. } => "rename the bank".into(),
            SbAction::DeleteBank(_) => "delete the bank".into(),
            SbAction::Play { .. } => "play the pad".into(),
            SbAction::Stop(_) | SbAction::StopAll => "stop the sound".into(),
            SbAction::Configure(_) => "change the pad".into(),
            SbAction::VoiceFx(_) => "set up the voice effect pad".into(),
            SbAction::FxRefresh => "read the voice effects".into(),
            SbAction::Import { path, .. } | SbAction::Replace { path, .. } => format!(
                "import {}",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "the sound".into())
            ),
            SbAction::Remove(_) => "remove the pad".into(),
            SbAction::Level(_) => "change the soundboard level".into(),
            SbAction::AllowAssistant(_) => "change the assistant setting".into(),
            SbAction::Surface { .. } | SbAction::Load => "open the soundboard".into(),
            SbAction::Retry => "switch the soundboard on again".into(),
            SbAction::ImportFolder { folder, .. } => format!(
                "add {}",
                folder
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "the folder".into())
            ),
            SbAction::LibraryRefresh => "read the library".into(),
            SbAction::LibraryPutOn { .. } => "put the sound on a pad".into(),
            SbAction::LibraryListen { .. } => "play the sound".into(),
            SbAction::SetClipInfo { .. } => "save the sound's info".into(),
            SbAction::CopyCredits => "make the credits".into(),
            SbAction::ExportBank { .. } => "export the bank".into(),
            SbAction::ImportBank { .. } => "import the bank".into(),
            SbAction::GenerateRecipes => "read the sound recipes".into(),
            SbAction::GeneratePreview { .. } => "preview the sound".into(),
            SbAction::Generate { .. } => "make the sound".into(),
        }
    }

    /// What to try next when it was refused. `voice_fx`: the service has voice effects switched on
    /// (D17.58).
    pub fn next(&self, voice_fx: bool) -> &'static str {
        match self {
            SbAction::Play { .. } | SbAction::LibraryListen { .. } if !voice_fx => {
                "Check the pad's sound in the inspector, or replace its clip."
            }
            SbAction::Import { .. } | SbAction::Replace { .. } => {
                "Pick a WAV, FLAC, MP3, Ogg or Opus file in your home folder, up to 15 minutes long."
            }
            SbAction::Play { .. } | SbAction::LibraryListen { .. } => {
                "Check the pad's sound in the inspector, or replace its clip. A voice effect pad \
                 needs its effect and channel to be there: check them in the inspector."
            }
            SbAction::VoiceFx(_) => {
                "Choose an effect from the list and a channel that is connected."
            }
            SbAction::ImportFolder { .. } => {
                "Pick a folder in your home folder with WAV, FLAC, MP3, Ogg or Opus files."
            }
            SbAction::ExportBank { .. } => {
                "Choose a new or empty folder in your home folder. The file browser can make one."
            }
            SbAction::ImportBank { .. } => {
                "Choose a folder that Export bank made: it has a bank.toml and a clips folder."
            }
            SbAction::SetClipInfo { .. } => {
                "Check the source link: it must start with http:// or https://."
            }
            SbAction::GeneratePreview { .. } => {
                "Check that the soundboard can play; press Try again if it was switched off."
            }
            SbAction::Generate { .. } => {
                "Choose an empty pad, or use Add to library and put the sound on a pad later."
            }
            _ => "Try again. If it keeps failing, restart norse-voiced.",
        }
    }

    /// Asked without a notice when refused (the lease).
    pub fn quiet(&self) -> bool {
        matches!(
            self,
            SbAction::Surface { .. }
                | SbAction::FxRefresh
                | SbAction::LibraryRefresh
                | SbAction::Load
                | SbAction::GenerateRecipes
        )
    }

    /// Sent without the window waiting for the answer (a sound is being made in the service).
    pub fn later(&self) -> bool {
        matches!(
            self,
            SbAction::GeneratePreview { .. } | SbAction::Generate { .. }
        )
    }
}

/// What the file browser was opened for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Browse {
    /// "Add sound…" into this empty slot.
    Add(u8),
    /// "Replace clip…" on this pad.
    Replace(String),
    /// "Add a folder…": every sound file in the folder and its folders.
    Folder,
    /// "Export bank…": a new or empty folder for this bank.
    ExportBank(String),
    /// "Import bank…": a folder Export bank made.
    ImportBank,
}

/// A pad that plays while held: by the pointer or by a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub pad_id: String,
    /// The key that holds it; `None` for the pointer.
    pub key: Option<eframe::egui::Key>,
    /// The window it is held in (the main window or the own window).
    pub viewport: eframe::egui::ViewportId,
}

/// A refused request, in plain English.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SbProblem {
    pub what: String,
    pub why: String,
    pub next: String,
}

/// What a bank name field is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Naming {
    New(String),
    Rename { bank_id: String, text: String },
}

/// Everything the Soundboard tab and its own window know.
pub struct SoundboardView {
    // ---- from the service ---------------------------------------------------------------------
    /// The banks, in their order (`index`).
    pub banks: Vec<SoundboardBank>,
    /// The bus, the lease, the assistant switch and what plays.
    pub status: SoundboardStatus,
    /// When `status` came, in egui time.
    pub status_at: f64,
    /// The banks were read since the tab opened (or the service came back).
    pub loaded: bool,
    // ---- this window only ---------------------------------------------------------------------
    /// The bank shown (`None`: the service's active one, or the first).
    pub bank: Option<String>,
    /// The selected slot of the shown bank (the inspector shows it).
    pub selected: Option<u8>,
    /// The own window "Voice Soundboard" is open.
    pub popout: bool,
    /// The inspector is open in a narrow window (wide windows always show it).
    pub inspector: bool,
    /// Whether the inspector's "More" section is expanded (remembered for this session).
    pub inspector_more: bool,
    /// The last refusal, until dismissed.
    pub problem: Option<SbProblem>,
    /// What an import did when it did not take everything ("3 of 7 added"), until dismissed.
    pub note: Option<SbProblem>,
    /// What the last folder or bank import said, until dismissed.
    pub report: Option<ReportCard>,
    /// The Library sheet.
    pub library: LibraryView,
    /// The "Generate a sound…" sheet.
    pub generate: GenerateView,
    /// The import that was sent and not answered yet: its folder (`None` for a bank folder)
    /// and whether it could make banks.
    pub(crate) pending_import: Option<(Option<PathBuf>, bool)>,
    /// A bank name being typed.
    pub naming: Option<Naming>,
    /// Delete was pressed once on this bank: the next press deletes.
    pub confirm_delete: Option<String>,
    /// A pad that plays while it is held.
    pub held: Option<Held>,
    /// What the service was last told about the tab and the own window.
    pub surfaces_sent: (bool, bool),
    /// A bank was asked for: show it when it comes.
    pub(crate) want_new_bank: bool,
    /// What the voice effect pad editor offers (VX8).
    pub fx: FxChoices,
    /// The file browser and what it is for.
    browser: Option<(Box<FileBrowser>, Browse)>,
    /// The folder the last sound came from.
    pub(crate) last_dir: Option<PathBuf>,
    /// An arrow key moved the focus: give it to this slot when it is drawn.
    pub(crate) focus_slot: Option<u8>,
}

impl Default for SoundboardView {
    fn default() -> Self {
        SoundboardView {
            banks: Vec::new(),
            status: SoundboardStatus::default(),
            status_at: 0.0,
            loaded: false,
            bank: None,
            selected: None,
            popout: false,
            inspector: false,
            inspector_more: false,
            problem: None,
            note: None,
            report: None,
            library: LibraryView::default(),
            generate: GenerateView::default(),
            pending_import: None,
            naming: None,
            confirm_delete: None,
            held: None,
            surfaces_sent: (false, false),
            want_new_bank: false,
            fx: FxChoices::default(),
            browser: None,
            last_dir: None,
            focus_slot: None,
        }
    }
}

impl Clone for SoundboardView {
    /// Everything but an open file browser.
    fn clone(&self) -> Self {
        SoundboardView {
            banks: self.banks.clone(),
            status: self.status.clone(),
            status_at: self.status_at,
            loaded: self.loaded,
            bank: self.bank.clone(),
            selected: self.selected,
            popout: self.popout,
            inspector: self.inspector,
            inspector_more: self.inspector_more,
            problem: self.problem.clone(),
            note: self.note.clone(),
            report: self.report.clone(),
            library: self.library.clone(),
            generate: self.generate.clone(),
            pending_import: self.pending_import.clone(),
            naming: self.naming.clone(),
            confirm_delete: self.confirm_delete.clone(),
            held: self.held.clone(),
            surfaces_sent: self.surfaces_sent,
            want_new_bank: self.want_new_bank,
            fx: self.fx.clone(),
            browser: None,
            last_dir: self.last_dir.clone(),
            focus_slot: self.focus_slot,
        }
    }
}

impl fmt::Debug for SoundboardView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SoundboardView")
            .field("banks", &self.banks.len())
            .field("bank", &self.bank)
            .field("selected", &self.selected)
            .field("popout", &self.popout)
            .field("browsing", &self.browser.as_ref().map(|b| &b.1))
            .finish_non_exhaustive()
    }
}

impl SoundboardView {
    // ---- what is shown ------------------------------------------------------------------------

    /// The bank shown: the one picked here, else the service's active one, else the first.
    pub fn shown_bank(&self) -> Option<&SoundboardBank> {
        let pick = |id: &Option<String>| {
            id.as_ref()
                .and_then(|id| self.banks.iter().find(|b| &b.id == id))
        };
        pick(&self.bank)
            .or_else(|| pick(&self.status.active_bank_id))
            .or_else(|| self.banks.first())
    }

    /// The pad in `slot` of the shown bank.
    pub fn pad_at(&self, slot: u8) -> Option<&SoundboardPad> {
        self.shown_bank()?
            .pads
            .iter()
            .find(|p| p.slot == Some(slot))
    }

    /// The pad `id` of the shown bank.
    pub fn pad(&self, id: &str) -> Option<&SoundboardPad> {
        self.shown_bank()?.pads.iter().find(|p| p.id == id)
    }

    /// The voice of `pad_id` in the shown bank while it plays (at `now`, egui time).
    pub fn voice(&self, pad_id: &str, now: f64) -> Option<&SoundboardActivePad> {
        let bank = self.shown_bank()?.id.as_str();
        self.status
            .active_pads
            .iter()
            .find(|v| v.bank_id == bank && v.pad_id == pad_id && !self.ran_out(v, now))
    }

    /// A sound plays (in any bank) at `now`. A voice effect pad that is on makes no sound and
    /// needs no drawing on a timer, so it does not count (CONTRIBUTING.md).
    pub fn any_playing(&self, now: f64) -> bool {
        self.status
            .active_pads
            .iter()
            .any(|v| !self.ran_out(v, now) && !self.is_fx_pad(&v.bank_id, &v.pad_id))
    }

    /// The pad `pad_id` of bank `bank_id` is a voice effect pad.
    pub fn is_fx_pad(&self, bank_id: &str, pad_id: &str) -> bool {
        self.banks
            .iter()
            .find(|b| b.id == bank_id)
            .and_then(|b| b.pads.iter().find(|p| p.id == pad_id))
            .is_some_and(|p| p.voice_fx.is_some())
    }

    /// Milliseconds since the status came.
    fn since_ms(&self, now: f64) -> u64 {
        ((now - self.status_at).max(0.0) * 1000.0) as u64
    }

    /// A one-shot that has run out by `now`.
    pub(crate) fn ran_out(&self, v: &SoundboardActivePad, now: f64) -> bool {
        v.remaining_ms.is_some_and(|r| self.since_ms(now) >= r)
    }

    /// Where a playing pad is at `now`, in milliseconds (a loop starts over).
    pub fn position_ms(&self, v: &SoundboardActivePad, now: f64) -> u64 {
        let pos = v.position_ms + self.since_ms(now);
        match (v.duration_ms, v.remaining_ms) {
            (Some(d), Some(_)) => pos.min(d),
            (Some(d), None) if d > 0 => pos % d,
            _ => pos,
        }
    }

    /// How far a playing pad is, 0 to 1, when its length is known.
    pub fn progress(&self, v: &SoundboardActivePad, now: f64) -> Option<f32> {
        let d = v.duration_ms.filter(|d| *d > 0)?;
        Some((self.position_ms(v, now) as f32 / d as f32).clamp(0.0, 1.0))
    }

    /// What tapping a pad does now: stop a toggle or loop that plays, else play it.
    pub fn trigger(&self, pad: &SoundboardPad, now: f64) -> SbAction {
        let stops = matches!(
            pad.mode,
            SoundboardPlayMode::Toggle | SoundboardPlayMode::Loop
        );
        if stops && self.voice(&pad.id, now).is_some() {
            SbAction::Stop(pad.id.clone())
        } else {
            SbAction::Play {
                pad_id: pad.id.clone(),
                cue_only: false,
            }
        }
    }

    /// The first empty slot of the shown bank.
    pub fn first_empty(&self) -> Option<u8> {
        (0..SLOTS).find(|s| self.pad_at(*s).is_none())
    }

    /// The selected slot when it is empty, else the first empty one.
    pub fn selected_empty_or_first(&self) -> Option<u8> {
        self.selected
            .filter(|s| *s < SLOTS && self.pad_at(*s).is_none())
            .or_else(|| self.first_empty())
    }

    /// The bank shows only the test tone or nothing (D17.33): the tab says how to add sounds.
    pub fn first_run(&self) -> bool {
        self.shown_bank()
            .is_some_and(|b| b.pads.iter().all(|p| p.id == "test-tone"))
    }

    // ---- the file browser ---------------------------------------------------------------------

    /// "Add sound…" or "Replace clip…" is open.
    pub fn browsing(&self) -> Option<&Browse> {
        self.browser.as_ref().map(|b| &b.1)
    }

    /// Opens the file browser for `what`, in `start` (else the last folder or home).
    pub fn open_browser(
        &mut self,
        what: Browse,
        start: Option<PathBuf>,
        pal: &crate::look::Palette,
    ) {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_absolute());
        let dir = [start, self.last_dir.clone(), home]
            .into_iter()
            .flatten()
            .find(|d| d.is_absolute() && d.is_dir())
            .unwrap_or_else(|| PathBuf::from("/"));
        use crate::filebrowser::{Mode, SOUNDBOARD_EXTENSIONS};
        let b = match what {
            Browse::Add(_) => FileBrowser::new(Mode::Open, dir, *pal)
                .title("Add sound")
                .filter(SOUNDBOARD_EXTENSIONS)
                .multiple(true),
            Browse::Replace(_) => FileBrowser::new(Mode::Open, dir, *pal)
                .title("Replace clip")
                .filter(SOUNDBOARD_EXTENSIONS),
            Browse::Folder => FileBrowser::new(Mode::Folder, dir, *pal)
                .title("Add a folder of sounds")
                .filter(SOUNDBOARD_EXTENSIONS)
                .reading(true),
            Browse::ExportBank(_) => FileBrowser::new(Mode::Folder, dir, *pal)
                .title("Export bank to a new folder")
                .filter(SOUNDBOARD_EXTENSIONS),
            Browse::ImportBank => FileBrowser::new(Mode::Folder, dir, *pal)
                .title("Import a bank folder")
                .reading(true),
        };
        self.browser = Some((Box::new(b), what));
    }

    /// The open file browser.
    pub fn browser_mut(&mut self) -> Option<&mut FileBrowser> {
        self.browser.as_mut().map(|b| b.0.as_mut())
    }

    /// Closes the file browser: with files, what to do with them.
    pub fn close_browser(&mut self, chosen: Vec<PathBuf>) -> Vec<SbAction> {
        let Some((_, what)) = self.browser.take() else {
            return Vec::new();
        };
        let Some(first) = chosen.first().cloned() else {
            return Vec::new();
        };
        self.last_dir = if matches!(
            what,
            Browse::Folder | Browse::ExportBank(_) | Browse::ImportBank
        ) {
            Some(first.clone())
        } else {
            first.parent().map(PathBuf::from)
        };
        match what {
            Browse::Add(slot) => self.plan_import(chosen, Some(slot), false),
            Browse::Folder => self.plan_import(chosen, None, false),
            Browse::ExportBank(bank_id) => vec![SbAction::ExportBank {
                bank_id,
                folder: first,
            }],
            Browse::ImportBank => vec![SbAction::ImportBank { folder: first }],
            Browse::Replace(pad_id) => vec![SbAction::Replace {
                pad_id,
                path: first,
            }],
        }
    }

    /// What to do with files and folders brought in (dropped or chosen): each folder goes to the
    /// service as [`SbAction::ImportFolder`] (it looks through the folder's folders too and says
    /// "x of y added" itself), and each file goes to the next empty slot from `from` (else the
    /// selected slot, else the first empty one). With `replace_first`, a first file dropped on a
    /// pad that has a sound replaces that pad's clip. When not every file gets a place,
    /// [`SoundboardView::note`] says "x of y added".
    pub fn plan_import(
        &mut self,
        items: Vec<PathBuf>,
        from: Option<u8>,
        replace_first: bool,
    ) -> Vec<SbAction> {
        self.note = None;
        let mut folders: Vec<SbAction> = Vec::new();
        let mut files: Vec<PathBuf> = Vec::new();
        let mut first_is_file = false;
        for (i, p) in items.into_iter().enumerate() {
            if p.is_dir() {
                folders.push(SbAction::ImportFolder {
                    folder: p,
                    new_banks: false,
                });
            } else {
                if i == 0 {
                    first_is_file = true;
                }
                files.push(p);
            }
        }
        if files.is_empty() {
            return folders;
        }
        let total = files.len();
        let mut actions = folders;
        let target = from.or(self.selected).or_else(|| self.first_empty());
        let mut files = files.into_iter();
        let mut added = 0;
        if replace_first
            && first_is_file
            && let Some(t) = target
            && let Some(p) = self.pad_at(t).cloned()
            && let Some(first) = files.next()
        {
            actions.push(SbAction::Replace {
                pad_id: p.id,
                path: first,
            });
            self.selected = Some(t);
            added += 1;
        }
        let start = target.unwrap_or(0);
        let mut free: Vec<u8> = (start..SLOTS)
            .chain(0..start)
            .filter(|s| self.pad_at(*s).is_none())
            .collect();
        free.reverse();
        for path in files {
            let Some(slot) = free.pop() else {
                break;
            };
            actions.push(SbAction::Import { path, slot });
            added += 1;
        }
        if added < total {
            let left = total - added;
            self.note = Some(SbProblem {
                what: format!("{added} of {total} added."),
                why: if added == 0 {
                    "Every pad in this bank has a sound.".into()
                } else {
                    format!(
                        "The bank had room for {added}; {left} {} left out.",
                        if left == 1 { "was" } else { "were" }
                    )
                },
                next: "Remove pads or use another bank for the rest.".into(),
            });
        }
        actions
    }

    // ---- requests -----------------------------------------------------------------------------

    /// What to read when the tab opens.
    pub fn refresh_requests() -> Vec<Request> {
        vec![Request::SoundboardList { bank_id: None }]
    }

    /// What the voice effect pad editor needs: the effects and the channels.
    pub fn fx_requests() -> Vec<Request> {
        vec![
            Request::VoiceFxList,
            Request::VoiceFxStatus { channel: None },
        ]
    }

    /// A pad id for a new voice effect pad: `fx-1`, `fx-2`, ... the first one not used.
    fn new_fx_pad_id(&self) -> String {
        let used: Vec<&str> = self
            .banks
            .iter()
            .flat_map(|b| b.pads.iter().map(|p| p.id.as_str()))
            .collect();
        (1..)
            .map(|n| format!("fx-{n}"))
            .find(|id| !used.contains(&id.as_str()))
            .unwrap_or_else(|| "fx-1".to_owned())
    }

    /// The requests for `a`, after its local part.
    pub fn requests_for(&mut self, a: SbAction) -> Vec<Request> {
        let by = StudioCaller::User;
        let bank_id = self.shown_bank().map(|b| b.id.clone());
        match a {
            SbAction::SelectBank(bank_id) => {
                if self.bank.as_deref() != Some(bank_id.as_str()) {
                    self.selected = None;
                }
                self.bank = Some(bank_id.clone());
                self.confirm_delete = None;
                vec![Request::SoundboardSelectBank { bank_id }]
            }
            SbAction::CreateBank(name) => {
                self.want_new_bank = true;
                vec![Request::SoundboardCreateBank { name, id: None, by }]
            }
            SbAction::RenameBank { bank_id, name } => {
                vec![Request::SoundboardRenameBank { bank_id, name }]
            }
            SbAction::DeleteBank(bank_id) => {
                self.confirm_delete = None;
                vec![Request::SoundboardDeleteBank { bank_id }]
            }
            SbAction::Play { pad_id, cue_only } => vec![Request::SoundboardPlay {
                bank_id,
                pad_id,
                cue_only,
                by,
            }],
            SbAction::Stop(pad_id) => vec![Request::SoundboardStop {
                pad_id,
                fade_ms: None,
                by,
            }],
            SbAction::StopAll => {
                self.held = None;
                vec![Request::SoundboardStopAll { fade_ms: None, by }]
            }
            SbAction::Configure(c) => {
                let Some(bank_id) = bank_id else {
                    return Vec::new();
                };
                vec![Request::SoundboardConfigurePad {
                    bank_id,
                    pad_id: c.pad_id,
                    slot: None,
                    label: c.label,
                    tint: c.tint,
                    mode: c.mode,
                    trim_start_ms: c.trim_start_ms,
                    trim_end_ms: c.trim_end_ms,
                    fade_in_ms: c.fade_in_ms,
                    fade_out_ms: c.fade_out_ms,
                    normalize: c.normalize,
                    gain_db: c.gain_db,
                    send_to_virtual_source: None,
                    cue_only: c.cue_only,
                    audio_path: None,
                    link_only: false,
                    by,
                }]
            }
            SbAction::VoiceFx(c) => {
                let Some(bank_id) = bank_id else {
                    return Vec::new();
                };
                let pad_id = c.pad_id.unwrap_or_else(|| self.new_fx_pad_id());
                if let Some(slot) = c.slot {
                    self.selected = Some(slot);
                }
                vec![Request::SoundboardConfigureVoiceFx {
                    bank_id,
                    pad_id,
                    slot: c.slot,
                    label: c.label,
                    tint: None,
                    mode: Some(c.mode),
                    voice_fx: c.voice_fx,
                    by,
                }]
            }
            SbAction::FxRefresh => {
                self.fx.stale = false;
                if self.fx.enabled {
                    Self::fx_requests()
                } else {
                    Vec::new()
                }
            }
            SbAction::Import { path, slot } => {
                let Some(bank_id) = bank_id else {
                    return Vec::new();
                };
                self.selected = Some(slot);
                vec![Request::SoundboardImportClip {
                    bank_id,
                    source_path: path,
                    pad_id: None,
                    slot: Some(slot),
                    label: None,
                    link_only: false,
                    normalize: None,
                    by,
                }]
            }
            SbAction::Replace { pad_id, path } => {
                let Some(bank_id) = bank_id else {
                    return Vec::new();
                };
                vec![Request::SoundboardConfigurePad {
                    bank_id,
                    pad_id,
                    slot: None,
                    label: None,
                    tint: None,
                    mode: None,
                    trim_start_ms: None,
                    trim_end_ms: None,
                    fade_in_ms: None,
                    fade_out_ms: None,
                    normalize: None,
                    gain_db: None,
                    send_to_virtual_source: None,
                    cue_only: None,
                    audio_path: Some(path),
                    link_only: false,
                    by,
                }]
            }
            SbAction::Remove(pad_id) => {
                let Some(bank_id) = bank_id else {
                    return Vec::new();
                };
                vec![Request::SoundboardClearPad {
                    bank_id,
                    pad_id,
                    by,
                }]
            }
            SbAction::Level(l) => vec![Request::SoundboardSetLevel {
                gain_db: l.gain_db,
                mute: l.mute,
                duck: l.duck,
                cue_only: l.cue_only,
                send_to_virtual_source: None,
            }],
            SbAction::AllowAssistant(allow) => vec![Request::SoundboardSetAllowAgent { allow }],
            SbAction::Retry => vec![
                Request::SoundboardRetry,
                // Pads whose file is back are available again: read them.
                Request::SoundboardList { bank_id: None },
            ],
            SbAction::ImportFolder { folder, new_banks } => {
                self.note = None;
                self.pending_import = Some((Some(folder.clone()), new_banks));
                vec![
                    Request::SoundboardImportFolder {
                        folder,
                        bank_id,
                        new_banks,
                        link_only: false,
                        max_files: None,
                        info: None,
                        by,
                    },
                    // The pads that came in: read them, whether or not the event reaches us.
                    Request::SoundboardList { bank_id: None },
                ]
            }
            SbAction::LibraryRefresh => {
                self.library.stale = false;
                vec![self.library.list_request()]
            }
            SbAction::LibraryPutOn { key, slot } => {
                let (Some(bank_id), Some(slot)) = (
                    bank_id,
                    slot.filter(|s| *s < SLOTS && self.pad_at(*s).is_none())
                        .or_else(|| self.selected_empty_or_first()),
                ) else {
                    return Vec::new();
                };
                self.selected = Some(slot);
                let mut reqs = self.library.put_on_requests(&key, &bank_id, slot, by);
                if !reqs.is_empty() {
                    reqs.push(self.library.list_request());
                }
                reqs
            }
            SbAction::LibraryListen { bank_id, pad_id } => vec![Request::SoundboardPlay {
                bank_id: Some(bank_id),
                pad_id,
                cue_only: true,
                by,
            }],
            SbAction::SetClipInfo { sha256, info } => vec![
                Request::SoundboardSetClipInfo { sha256, info, by },
                self.library.list_request(),
            ],
            SbAction::CopyCredits => vec![Request::SoundboardCredits { bank_id: None }],
            SbAction::ExportBank { bank_id, folder } => {
                vec![Request::SoundboardExportBank {
                    bank_id,
                    folder,
                    by,
                }]
            }
            SbAction::ImportBank { folder } => {
                self.note = None;
                self.pending_import = Some((None, false));
                vec![
                    Request::SoundboardImportBank { folder, by },
                    Request::SoundboardList { bank_id: None },
                ]
            }
            SbAction::Surface { surface, open } => {
                if open {
                    self.fx.stale = true;
                }
                if surface == SURFACE_TAB {
                    self.surfaces_sent.0 = open;
                } else {
                    self.surfaces_sent.1 = open;
                }
                vec![Request::SoundboardOpenSurface {
                    open,
                    surface: Some(surface.to_owned()),
                }]
            }
            SbAction::Load => {
                self.loaded = true;
                Self::refresh_requests()
            }
            SbAction::GenerateRecipes => vec![Request::SoundboardRecipes],
            SbAction::GeneratePreview { recipe, params } => {
                vec![Request::SoundboardPreviewSound { recipe, params }]
            }
            SbAction::Generate {
                recipe,
                params,
                slot,
                library_only,
            } => vec![Request::SoundboardGenerateSound {
                recipe,
                params,
                bank_id: if library_only { None } else { bank_id },
                slot: if library_only { None } else { slot },
                library_only,
                by,
            }],
        }
    }

    /// Takes an answer; returns the follow-ups it asks for. Other answers are left alone
    /// (`None`).
    pub fn apply(&mut self, resp: Response, now: f64) -> Option<Vec<Request>> {
        match resp {
            Response::SoundboardList { banks, status } => {
                self.loaded = true;
                self.set_banks(banks);
                self.set_status(status, now);
            }
            Response::SoundboardBank { bank } => {
                let id = bank.id.clone();
                match self.banks.iter_mut().find(|b| b.id == id) {
                    Some(b) => *b = bank,
                    None => self.banks.push(bank),
                }
                self.banks.sort_by_key(|b| b.index);
                if std::mem::take(&mut self.want_new_bank) {
                    self.bank = Some(id.clone());
                    self.selected = None;
                    return Some(vec![Request::SoundboardSelectBank { bank_id: id }]);
                }
            }
            Response::SoundboardBankDeleted { bank_id } => {
                self.banks.retain(|b| b.id != bank_id);
                if self.bank.as_deref() == Some(bank_id.as_str()) {
                    self.bank = None;
                    self.selected = None;
                }
            }
            Response::SoundboardPad { bank_id, pad } => {
                if let Some(b) = self.banks.iter_mut().find(|b| b.id == bank_id) {
                    match b.pads.iter_mut().find(|p| p.id == pad.id) {
                        Some(p) => *p = pad,
                        None => b.pads.push(pad),
                    }
                    b.pads.sort_by_key(|p| p.slot);
                }
            }
            Response::SoundboardStatus { status } => self.set_status(status, now),
            Response::VoiceFxEffects { effects, .. } => {
                self.fx.effects = effects;
                self.fx.loaded = true;
            }
            Response::VoiceFx { status, .. } => {
                self.fx.channels = status
                    .channels
                    .iter()
                    .map(|c| (c.channel.clone(), c.label.clone()))
                    .collect();
            }
            Response::SoundboardImportReport { report } => {
                let (folder, new_banks) = self.pending_import.take().unwrap_or((None, false));
                self.report = Some(ReportCard {
                    report,
                    folder,
                    new_banks,
                });
                self.library.stale = true;
            }
            Response::SoundboardLibrary { clips } => self.library.set_clips(clips),
            Response::SoundboardRecipes { recipes } => {
                self.generate.busy = false;
                self.generate.set_recipes(recipes);
            }
            Response::SoundboardPreview { duration_ms } => {
                self.generate.busy = false;
                self.generate.status = Some(format!(
                    "Playing {} in your headphones. Nothing was stored.",
                    length_text(duration_ms)
                ));
            }
            Response::SoundboardGenerated {
                sound,
                bank_id,
                pad,
            } => {
                self.generate.busy = false;
                self.library.stale = true;
                let line = match (&pad, &bank_id) {
                    (Some(pad), Some(bank_id)) => {
                        let slot = pad.slot.map_or(0, |s| u32::from(s) + 1);
                        let bank = self
                            .banks
                            .iter()
                            .find(|b| &b.id == bank_id)
                            .map_or_else(|| bank_id.clone(), |b| b.name.clone());
                        format!(
                            "Added \u{201c}{}\u{201d} ({}) to pad {slot} of {bank}. It is in the \
                             library too.",
                            sound.title,
                            length_text(sound.duration_ms)
                        )
                    }
                    _ => format!(
                        "Added \u{201c}{}\u{201d} ({}) to the library. Put it on a pad from \
                         there.",
                        sound.title,
                        length_text(sound.duration_ms)
                    ),
                };
                self.generate.status = Some(line);
                if let (Some(pad), Some(bank_id)) = (pad, bank_id) {
                    // The pad it was opened from is taken now.
                    if self.generate.slot == pad.slot {
                        self.generate.slot = None;
                    }
                    if let Some(b) = self.banks.iter_mut().find(|b| b.id == bank_id) {
                        match b.pads.iter_mut().find(|p| p.id == pad.id) {
                            Some(p) => *p = *pad,
                            None => b.pads.push(*pad),
                        }
                        b.pads.sort_by_key(|p| p.slot);
                    }
                }
                if self.library.open {
                    return Some(vec![self.library.list_request()]);
                }
            }
            Response::SoundboardCredits { credits } => self.library.credits(credits),
            Response::SoundboardBankExport { export } => {
                let name = self
                    .banks
                    .iter()
                    .find(|b| b.id == export.bank_id)
                    .map(|b| b.name.clone())
                    .unwrap_or_else(|| export.bank_id.clone());
                let mut why = format!(
                    "{} pad{} and {} sound file{} are in {}.",
                    export.pads,
                    if export.pads == 1 { "" } else { "s" },
                    export.clips,
                    if export.clips == 1 { "" } else { "s" },
                    export.folder.display()
                );
                if !export.skipped.is_empty() {
                    why.push_str(&format!(" Left out: {}.", export.skipped.join(", ")));
                }
                self.note = Some(SbProblem {
                    what: format!("Exported the bank {name}."),
                    why,
                    next: "Share the whole folder. Import bank adds it as a new bank.".into(),
                });
            }
            _ => return None,
        }
        Some(Vec::new())
    }

    /// Takes a soundboard event; `false` for other events.
    pub fn on_event(&mut self, ev: &Event, now: f64) -> bool {
        match ev {
            Event::SoundboardChanged { banks, status } => {
                self.library.stale = true;
                self.set_banks(banks.clone());
                self.set_status((**status).clone(), now);
            }
            Event::SoundboardState { status } | Event::SoundboardPadFinished { status, .. } => {
                self.set_status((**status).clone(), now)
            }
            _ => return false,
        }
        true
    }

    fn set_banks(&mut self, mut banks: Vec<SoundboardBank>) {
        banks.sort_by_key(|b| b.index);
        for b in &mut banks {
            b.pads.sort_by_key(|p| p.slot);
        }
        self.banks = banks;
        if let Some(id) = &self.bank
            && !self.banks.iter().any(|b| &b.id == id)
        {
            self.bank = None;
            self.selected = None;
        }
    }

    fn set_status(&mut self, status: SoundboardStatus, now: f64) {
        // The service's active bank moved (a key, the assistant, another window): show it.
        if let (Some(old), Some(new)) = (&self.status.active_bank_id, &status.active_bank_id)
            && old != new
            && self.banks.iter().any(|b| &b.id == new)
        {
            self.bank = Some(new.clone());
            self.selected = None;
        }
        self.status = status;
        self.status_at = now;
        if let Some(h) = &self.held
            && !self.status.active_pads.iter().any(|v| v.pad_id == h.pad_id)
        {
            self.held = None;
        }
    }

    /// Per-frame hook while soundboard is shown; completion arrives via [`Event::SoundboardPadFinished`].
    pub fn tick(&mut self, _now: f64) -> Vec<Request> {
        Vec::new()
    }

    /// The service went away: what it said is gone, the choices stay.
    pub fn forget(&mut self) {
        *self = SoundboardView {
            bank: self.bank.take(),
            inspector_more: self.inspector_more,
            last_dir: self.last_dir.take(),
            library: LibraryView {
                open: self.library.open,
                sources: self.library.sources,
                query: std::mem::take(&mut self.library.query),
                ..LibraryView::default()
            },
            generate: GenerateView {
                open: self.generate.open,
                recipe: self.generate.recipe.take(),
                ..GenerateView::default()
            },
            fx: FxChoices {
                enabled: self.fx.enabled,
                ..FxChoices::default()
            },
            ..SoundboardView::default()
        };
    }
}

/// A play mode's name on a pad and in the inspector.
pub fn mode_name(m: SoundboardPlayMode) -> &'static str {
    match m {
        SoundboardPlayMode::OneShot => "One-shot",
        SoundboardPlayMode::Toggle => "Toggle",
        SoundboardPlayMode::Hold => "Hold",
        SoundboardPlayMode::Loop => "Loop",
    }
}

/// The play modes in their order.
pub const MODES: [SoundboardPlayMode; 4] = [
    SoundboardPlayMode::OneShot,
    SoundboardPlayMode::Toggle,
    SoundboardPlayMode::Hold,
    SoundboardPlayMode::Loop,
];

/// The colours a pad can have, in their order (`nv_soundboard::PadTint`).
pub const TINTS: [SoundboardPadTint; 6] = [
    SoundboardPadTint::Neutral,
    SoundboardPadTint::Accent,
    SoundboardPadTint::Success,
    SoundboardPadTint::Warning,
    SoundboardPadTint::Danger,
    SoundboardPadTint::Muted,
];

/// A colour's name.
pub fn tint_name(t: SoundboardPadTint) -> &'static str {
    match t {
        SoundboardPadTint::Neutral => "Plain",
        SoundboardPadTint::Accent => "Accent",
        SoundboardPadTint::Success => "Green",
        SoundboardPadTint::Warning => "Amber",
        SoundboardPadTint::Danger => "Red",
        SoundboardPadTint::Muted => "Grey",
    }
}

/// The length a pad plays (after the trim), in milliseconds, when known.
pub fn played_ms(p: &SoundboardPad) -> Option<u64> {
    let len = p.clip.duration_ms?;
    let end = p.trim_end_ms.unwrap_or(len).min(len);
    Some(end.saturating_sub(p.trim_start_ms))
}

/// A length for a pad: `0.3 s` under ten seconds, `00:14` up to an hour.
pub fn length_text(ms: u64) -> String {
    if ms < 10_000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        let s = ms / 1000;
        if s >= 3600 {
            format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
        } else {
            format!("{:02}:{:02}", s / 60, s % 60)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_ipc::SoundboardClipRef;

    fn pad(id: &str, slot: u8, mode: SoundboardPlayMode) -> SoundboardPad {
        SoundboardPad {
            id: id.into(),
            label: id.into(),
            slot: Some(slot),
            tint: None,
            mode,
            trim_start_ms: 0,
            trim_end_ms: None,
            fade_in_ms: 5,
            fade_out_ms: 150,
            normalize: true,
            gain_db: 0.0,
            send_to_virtual_source: true,
            cue_only: false,
            clip: SoundboardClipRef {
                path: "x.wav".into(),
                storage: Default::default(),
                original_name: None,
                sha256: None,
                duration_ms: Some(2000),
            },
            loudness: None,
            waveform: Vec::new(),
            playing: false,
            unavailable_reason: None,
            voice_fx: None,
        }
    }

    fn view() -> SoundboardView {
        let mut v = SoundboardView::default();
        v.apply(
            Response::SoundboardList {
                banks: vec![SoundboardBank {
                    id: "a".into(),
                    name: "A".into(),
                    index: 0,
                    pads: vec![
                        pad("one", 0, SoundboardPlayMode::OneShot),
                        pad("bed", 1, SoundboardPlayMode::Loop),
                    ],
                }],
                status: SoundboardStatus::default(),
            },
            0.0,
        );
        v
    }

    fn voice(pad: &str, remaining: Option<u64>) -> SoundboardActivePad {
        SoundboardActivePad {
            bank_id: "a".into(),
            pad_id: pad.into(),
            label: pad.into(),
            cue_only: false,
            position_ms: 500,
            duration_ms: Some(2000),
            remaining_ms: remaining,
            by: StudioCaller::User,
        }
    }

    #[test]
    fn a_one_shot_runs_out_and_clears_on_finished_event() {
        let mut v = view();
        v.apply(
            Response::SoundboardStatus {
                status: SoundboardStatus {
                    active_pads: vec![voice("one", Some(1500))],
                    ..SoundboardStatus::default()
                },
            },
            10.0,
        );
        assert!(v.any_playing(10.0));
        assert_eq!(v.position_ms(&v.status.active_pads[0], 11.0), 1500);
        assert!(v.tick(11.0).is_empty());
        assert!(!v.any_playing(11.6));
        assert!(v.tick(11.6).is_empty(), "does not poll SoundboardStatus");
        assert!(v.on_event(
            &Event::SoundboardPadFinished {
                bank_id: "a".into(),
                pad_id: "one".into(),
                status: Box::new(SoundboardStatus::default()),
            },
            11.6,
        ));
        assert!(v.status.active_pads.is_empty());
    }

    #[test]
    fn a_loop_starts_over_and_tapping_it_stops_it() {
        let mut v = view();
        v.status.active_pads = vec![voice("bed", None)];
        v.status_at = 0.0;
        assert_eq!(v.position_ms(&v.status.active_pads[0], 2.0), 500);
        let bed = v.pad("bed").unwrap().clone();
        assert_eq!(v.trigger(&bed, 2.0), SbAction::Stop("bed".into()));
        let one = v.pad("one").unwrap().clone();
        assert!(matches!(v.trigger(&one, 2.0), SbAction::Play { .. }));
    }

    #[test]
    fn a_new_bank_is_shown_when_it_comes() {
        let mut v = view();
        let r = v.requests_for(SbAction::CreateBank("Stream".into()));
        assert!(matches!(r[0], Request::SoundboardCreateBank { .. }));
        let more = v.apply(
            Response::SoundboardBank {
                bank: SoundboardBank {
                    id: "stream".into(),
                    name: "Stream".into(),
                    index: 1,
                    pads: Vec::new(),
                },
            },
            0.0,
        );
        assert_eq!(v.shown_bank().unwrap().id, "stream");
        assert_eq!(
            more,
            Some(vec![Request::SoundboardSelectBank {
                bank_id: "stream".into()
            }])
        );
    }

    #[test]
    fn lengths_read_well() {
        assert_eq!(length_text(300), "0.3 s");
        assert_eq!(length_text(14_200), "00:14");
        assert_eq!(length_text(3_725_000), "1:02:05");
    }
}

#[cfg(test)]
mod follow_tests {
    use super::*;

    fn bank(id: &str, index: u8) -> SoundboardBank {
        SoundboardBank {
            id: id.into(),
            name: id.into(),
            index,
            pads: Vec::new(),
        }
    }

    #[test]
    fn the_bank_shown_follows_the_services_active_bank_when_it_changes() {
        let mut v = SoundboardView::default();
        let st = |a: &str| SoundboardStatus {
            active_bank_id: Some(a.into()),
            ..SoundboardStatus::default()
        };
        v.apply(
            Response::SoundboardList {
                banks: vec![bank("a", 0), bank("b", 1)],
                status: st("a"),
            },
            0.0,
        );
        v.bank = Some("a".into());
        v.selected = Some(3);
        // The same bank again: nothing moves.
        v.on_event(
            &Event::SoundboardState {
                status: Box::new(st("a")),
            },
            1.0,
        );
        assert_eq!((v.bank.as_deref(), v.selected), (Some("a"), Some(3)));
        // The assistant or a key picked another one: it is shown.
        v.on_event(
            &Event::SoundboardState {
                status: Box::new(st("b")),
            },
            2.0,
        );
        assert_eq!(v.shown_bank().unwrap().id, "b");
        assert_eq!(v.selected, None);
    }

    #[test]
    fn plan_import_fills_free_slots_in_order_and_says_x_of_y() {
        let mut v = SoundboardView::default();
        v.apply(
            Response::SoundboardList {
                banks: vec![bank("a", 0)],
                status: SoundboardStatus::default(),
            },
            0.0,
        );
        let files: Vec<PathBuf> = (0..20).map(|i| format!("/x/{i}.wav").into()).collect();
        let a = v.plan_import(files.clone(), Some(14), false);
        let slots: Vec<u8> = a
            .iter()
            .map(|a| match a {
                SbAction::Import { slot, .. } => *slot,
                _ => 99,
            })
            .collect();
        assert_eq!(slots[..4], [14, 15, 0, 1], "from the target, then round");
        assert_eq!(a.len(), 16);
        assert_eq!(v.note.as_ref().unwrap().what, "16 of 20 added.");
        let a = v.plan_import(files[..2].to_vec(), None, false);
        assert_eq!(a.len(), 2);
        assert!(v.note.is_none(), "all fit: the old note goes");
    }
}
