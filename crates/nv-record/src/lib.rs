//! Norse Voice: crash-safe WAV/BWF/RF64 recording with a journal, recovery and file naming
//!
//! Plan: our design notes (D17).
//!
//! A pure library: no audio devices and no PipeWire. The engine feeds it interleaved `f32`
//! frames. One take is one folder with one WAV/BWF file per track plus the journal `take.toml`.
//!
//! * [`Take`] writes a take and keeps the journal. The caller decides when to [`Take::flush`]
//!   (header update, about every second) and [`Take::sync`] (`fdatasync`, every 2 s, D17.13).
//! * A transmitter that drops out must be written as silence ([`Take::write_silence`]) so all
//!   tracks stay the same length; mark it with [`Take::tx_dropped`] / [`Take::tx_back`].
//! * [`recover_take`] repairs a take whose journal still says `recording`.
//! * [`Transport`] is the state machine (idle, recording, paused, stopped) with pause, resume,
//!   pick-up, pre-roll, "Continue this take", automatic pause and the rule that the agent cannot
//!   start or resume.
//! * [`EditList`] is the non-destructive cut list `edits.toml` with undo and redo (D17.16).
//! * [`peaks`] is the min/max peak pyramid for the timeline.
//! * [`library`] lists takes in a recordings directory with metadata.
//! * [`naming`] builds safe folder and file names, [`disk`] does the free-space arithmetic.

mod caller;
pub mod disk;
pub mod edits;
mod error;
mod journal;
pub mod library;
pub mod naming;
pub mod peaks;
mod recover;
mod take;
mod time;
mod transport;
pub mod trash;
mod wav;

pub use caller::Caller;
pub use edits::{
    Applied, CHAPTER_RETAKE_WHY, Change, ChapterSpan, Cut, EDITS_FILE, EditList, EditMarker,
    EditState, GainEntry, Nudge, Op, Part, PartPlan, PartWindow, Piece, SilenceEntry, SilenceFill,
    Step, TrackPlan,
};
pub use error::{Error, Result};
pub use journal::{
    JOURNAL_FILE, Journal, JournalTrack, Marker, MarkerKind, Pause, PauseBy, RecoveryInfo,
    RecoveryTrackInfo, SoundboardHit, TakeState, VoiceFxUse, add_soundboard_hits,
    add_voice_fx_uses, read_soundboard_hits, read_voice_fx_uses, set_soundboard_hits_removed,
};
pub use library::{TakeStatus, TakeSummary, TrackSummary, inspect_take, list_takes};
pub use recover::{RecoveryReport, TrackRecovery, find_unfinished, recover_take};
pub use take::{SOUNDBOARD_TRACK_FILE, Take, TakeOptions, TrackSpec};
pub use time::CivilTime;
pub use transport::{
    AutoPauseConfig, AutoPauseEvent, AutoPauseNote, Clock, ContinueOptions, LocalClock,
    ManualClock, PreRoll, ResumeOptions, Resumed, Status, Stopped, SystemClock, Transport,
    TransportState,
};
pub use trash::{
    TrashEnv, TrashError, TrashedTake, delete_take_permanently, move_take_to_trash,
    move_take_to_trash_with_env, parse_trashinfo, percent_decode_path, percent_encode_path,
    restore_take_from_trash,
};
pub use wav::{BextInfo, DEFAULT_RF64_LIMIT, Format, HEADER_LEN, SampleFormat, WavWriter};
