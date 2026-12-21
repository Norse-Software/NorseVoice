//! Recording Studio CLI subcommands (`norse-voice-ctl studio ...`, D17.29).
//!
//! All safety rules live in `norse-voiced`. In particular, `studio record` and `studio resume`
//! always create a pending confirmation via `StudioRequestStart` / `StudioRequestResume` and never
//! bypass in-app approval.

use crate::args::{GlobalFlags, parse_global_flag, parse_ms, take_flag_value};
use nv_ipc::{
    AutoPauseConfig, Client, Event, ExportFormatSpec, ExportJobState, ExportJobStatus,
    ExportPresetSummary, ExportWhat, LoopbackState, PendingConfirmation, PendingState,
    PrompterState, Request, Response, ResumeMode, StudioCaller, StudioCut, StudioEditApplied,
    StudioEditOp, StudioEditState, StudioEditStep, StudioMarker, StudioMarkerKind, StudioNewMarker,
    StudioStatus, StudioTakeDetail, StudioTransportState,
};
use serde::Serialize;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const EXPORT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const EXPORT_WAIT_TIMEOUT: Duration = Duration::from_secs(600);

pub const STUDIO_HELP: &str = "\
norse-voice-ctl studio: control the Recording Studio through the Norse Voice service

Usage: norse-voice-ctl [--json] [--socket <path>] studio <command>

Studio commands:
  status                         Show recorder state, position, loudness, and pending requests
  record [--source <id>] [--title <name>] [--count-in <ms>]
                                 Request to start recording (requires confirmation in the app)
  pause                          Pause the active recording
  resume [--mode here|pick-up] [--preroll <secs>]
                                 Request to resume a paused recording (requires confirmation in app).
                                 pick-up goes back to the start of the current line, or to the last
                                 marker, and keeps what you said since as a cut you can restore
  stop                           Stop the active recording cleanly
  marker [--label <text>] [--at-ms <ms> [--edited]]
                                 Add a marker at the current position (or at <ms> in the take).
                                 --at-ms counts raw recording time; --edited counts the time the
                                 timeline shows (with cuts, such as the count-in, removed)
  retake [--line <id>]           Mark a retake on the active teleprompter line
  cut <take> <from> <to> [--edited] [--why <reason>]
                                 Cut a range from a take (time: 1.5, mm:ss.mmm, or hh:mm:ss.mmm).
                                 Times are raw recording time; --edited uses the time the timeline
                                 shows instead
  split-at <take> <time>         Set a split point on every track (raw recording time); the piece
                                 between split points can then be picked and deleted in the app
  undo <take> [--agent]          Undo the latest edit step on a take (or top assistant step)
  history <take>                 Show the edit history of a take
  auto-pause [--tx-dropout on|off] [--silence <secs>|off] [--script-end on|off]
                                 Show or change when recording pauses by itself (silence: 10 to 300 s)
  export-presets                 List available export presets
  export <take> <out-dir-or-file> [--preset <id>] [--what mix|tracks|parts|lines] [--wait] [--raw|--enhanced]
                                 Export a take (optionally wait until finished). Edited by
                                 default; --raw is Original (no edits, no Enhance), --enhanced
                                 is the edits with the Enhance version
  rename <take> <name>           Give a take a new name (the folder and files stay as they are)
  hit list <take>                List the soundboard sounds played into a take, numbered from 1
  hit remove <take> <n>...       Take soundboard hits out of the take's mix (a new version of the
                                 mix; Mix.wav and Soundboard.wav stay as recorded)
  hit restore <take> <n>...      Put removed hits back into the mix
  hit undo <take>                Go back to the mix before the last remove or restore
  apply-effect <take> <effect> [--amount <0-100>] [--track <name>]... [--plain] [--no-select] [--wait]
                                 Apply a voice effect to a finished take, as a new version made
                                 from the raw tracks (the recording is unchanged). The effects are
                                 deeper, higher, giant, tiny, robot, walkie-talkie, phone-call,
                                 megaphone, cave, echo and disguise, or a saved effect's id.
                                 --plain leaves out the mixer's voice settings; --no-select makes the version without using it
  apply-effect <take> on|off     Use the version with the effect, or go back to the original
  chapters <take>                List the chapters in play order, with every reading of each
  retake-chapter <take> <chapter> [--count-in <ms>]
                                 Request to read one chapter again (requires confirmation in the
                                 app). The teleprompter starts at the chapter's first line, the
                                 recording stops after its last, and the new reading plays in the
                                 chapter's place (also in one file per chapter)
  use-reading <take> <chapter> <reading>
                                 Hear another reading of a chapter (1 is the first; undoable)
  clean-gaps <take> [--pause <ms>] [--preview]
                                 Clean gaps between lines: on a take read with the teleprompter,
                                 the breath and the click of Next line between two lines become a
                                 pause of room tone (default 500 ms, 250 to 1500; half of it before
                                 the first line and after the last). Speech is never cut; unsure
                                 line changes are left and listed. --preview only lists the gaps.
                                 One step you can undo with 'studio undo'
  delete-take <take> --yes       Move a stopped take folder to Trash (requires --yes)
  help                           Show this help

Global options (--json, --socket <path>, -h/--help, -V/--version) may appear anywhere.
";

/// Parsed `norse-voice-ctl studio ...` subcommand.
#[derive(Debug, PartialEq)]
pub enum StudioCommand {
    Status,
    /// `apply-effect` (VX7).
    ApplyEffect(crate::voice_fx_apply::ApplyFx),
    Record {
        sources: Vec<String>,
        title: Option<String>,
        count_in_ms: Option<u64>,
    },
    Pause,
    Resume {
        mode: ResumeMode,
        preroll_secs: f32,
    },
    Stop,
    Marker {
        label: Option<String>,
        at_ms: Option<u64>,
        edited: bool,
    },
    Retake {
        line: Option<String>,
    },
    Cut {
        take: String,
        from_secs: f64,
        to_secs: f64,
        why: Option<String>,
        edited: bool,
    },
    Undo {
        take: String,
        by: Option<StudioCaller>,
    },
    History {
        take: String,
    },
    AutoPause {
        tx_dropout: Option<bool>,
        /// `Some(None)` turns the silence rule off.
        silence_secs: Option<Option<u32>>,
        script_end: Option<bool>,
    },
    ExportPresets,
    Export {
        take: String,
        out: PathBuf,
        preset: Option<String>,
        what: ExportWhat,
        wait: bool,
        raw: bool,
        enhanced: bool,
    },
    DeleteTake {
        take: String,
        yes: bool,
    },
    SplitAt {
        take: String,
        at_secs: f64,
    },
    Rename {
        take: String,
        name: String,
    },
    /// `studio hit list|remove|restore|undo`: soundboard hits in a take's mix.
    Hit {
        action: HitAction,
        take: String,
        /// Hit numbers from 1.
        hits: Vec<u32>,
    },
    Chapters {
        take: String,
    },
    RetakeChapter {
        take: String,
        chapter: u32,
        count_in_ms: Option<u64>,
    },
    UseReading {
        take: String,
        chapter: u32,
        reading: u32,
    },
    /// `clean-gaps <take> [--pause <ms>] [--preview]` (D17.47).
    CleanGaps {
        take: String,
        pause_ms: Option<u32>,
        preview: bool,
    },
    Help,
}

/// What `studio hit` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitAction {
    List,
    Remove,
    Restore,
    Undo,
}

/// Parses everything after the `studio` keyword.
pub fn parse_studio_args<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let sub = loop {
        let Some(token) = args.next() else {
            return Ok(StudioCommand::Help);
        };
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        }
        break token;
    };

    if globals.help {
        return Ok(StudioCommand::Help);
    }

    let cmd = match sub.as_str() {
        "help" => {
            reject_extra_args("studio help", args, globals)?;
            StudioCommand::Help
        }
        "status" => {
            reject_extra_args("studio status", args, globals)?;
            StudioCommand::Status
        }
        "pause" => {
            reject_extra_args("studio pause", args, globals)?;
            StudioCommand::Pause
        }
        "stop" => {
            reject_extra_args("studio stop", args, globals)?;
            StudioCommand::Stop
        }
        "record" => parse_record(args, globals)?,
        "resume" => parse_resume(args, globals)?,
        "marker" => parse_marker(args, globals)?,
        "retake" => parse_retake(args, globals)?,
        "cut" => parse_cut(args, globals)?,
        "split-at" => parse_split_at(args, globals)?,
        "undo" => parse_undo(args, globals)?,
        "history" => parse_history(args, globals)?,
        "auto-pause" => parse_auto_pause(args, globals)?,
        "export-presets" => {
            reject_extra_args("studio export-presets", args, globals)?;
            StudioCommand::ExportPresets
        }
        "export" => parse_export(args, globals)?,
        "delete-take" => parse_delete_take(args, globals)?,
        "rename" => parse_rename(args, globals)?,
        "hit" | "hits" => parse_hit(args, globals)?,
        "apply-effect" => crate::voice_fx_apply::parse(args, globals)?,
        "chapters" | "retake-chapter" | "use-reading" => parse_chapters(&sub, args, globals)?,
        "clean-gaps" => parse_clean_gaps(args, globals)?,
        other => {
            return Err(format!(
                "Unknown studio command '{other}'. Run 'norse-voice-ctl studio --help' for the list of studio commands."
            ));
        }
    };

    if globals.help {
        return Ok(StudioCommand::Help);
    }
    Ok(cmd)
}

fn reject_extra_args<I: Iterator<Item = String>>(
    name: &str,
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<(), String> {
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for '{name}'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        }
        return Err(format!("'{name}' takes no arguments, but got '{token}'."));
    }
    Ok(())
}

fn parse_record<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut sources = Vec::new();
    let mut title = None;
    let mut count_in_ms = None;

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--source", &mut args, "a source id")? {
            sources.push(val);
        } else if let Some(val) = take_flag_value(&token, "--title", &mut args, "a take title")? {
            title = Some(val);
        } else if let Some(val) = take_flag_value(&token, "--count-in", &mut args, "milliseconds")?
        {
            count_in_ms = Some(parse_ms(&val, "--count-in")?);
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio record'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        } else {
            return Err(format!(
                "'studio record' takes no positional arguments, but got '{token}'."
            ));
        }
    }

    Ok(StudioCommand::Record {
        sources,
        title,
        count_in_ms,
    })
}

fn parse_resume<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut mode = ResumeMode::Here;
    let mut preroll_secs = 0.0_f32;

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--mode", &mut args, "'here' or 'pick-up'")? {
            mode = parse_resume_mode(&val)?;
        } else if let Some(val) = take_flag_value(&token, "--preroll", &mut args, "seconds")? {
            preroll_secs = parse_preroll(&val)?;
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio resume'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        } else {
            return Err(format!(
                "'studio resume' takes no positional arguments, but got '{token}'."
            ));
        }
    }

    Ok(StudioCommand::Resume { mode, preroll_secs })
}

fn parse_marker<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut label = None;
    let mut at_ms = None;
    let mut edited = false;

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--label", &mut args, "label text")? {
            label = Some(val);
        } else if let Some(val) = take_flag_value(&token, "--at-ms", &mut args, "milliseconds")? {
            at_ms = Some(parse_ms(&val, "--at-ms")?);
        } else if token == "--edited" {
            edited = true;
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio marker'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        } else {
            return Err(format!(
                "'studio marker' takes no positional arguments, but got '{token}'."
            ));
        }
    }

    if edited && at_ms.is_none() {
        return Err("'--edited' only makes sense with '--at-ms' for 'studio marker'.".into());
    }

    Ok(StudioCommand::Marker {
        label,
        at_ms,
        edited,
    })
}

fn parse_retake<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut line = None;

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--line", &mut args, "a line id")? {
            line = Some(val);
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio retake'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        } else {
            return Err(format!(
                "'studio retake' takes no positional arguments, but got '{token}'."
            ));
        }
    }

    Ok(StudioCommand::Retake { line })
}

fn parse_cut<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut why = None;
    let mut edited = false;
    let mut pos = Vec::new();

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token == "--edited" {
            edited = true;
        } else if let Some(val) = take_flag_value(&token, "--why", &mut args, "a reason")? {
            why = Some(val);
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio cut'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        } else {
            pos.push(token);
        }
    }

    if globals.help || globals.version {
        return Ok(StudioCommand::Help);
    }

    let got = pos.len();
    let [take, from_raw, to_raw]: [String; 3] = pos.try_into().map_err(|_| {
        let problem = if got < 3 {
            "is missing arguments"
        } else {
            "got too many arguments"
        };
        format!(
            "'studio cut' {problem}. Usage: norse-voice-ctl studio cut <take> <from> <to> [--edited] [--why <reason>]"
        )
    })?;

    if take.trim().is_empty() {
        return Err("'studio cut' needs a non-empty take id.".into());
    }

    let from_secs = parse_time_secs(&from_raw, "<from>")?;
    let to_secs = parse_time_secs(&to_raw, "<to>")?;
    if from_secs >= to_secs {
        return Err(format!(
            "'studio cut' end time must be after start time ('{from_raw}' >= '{to_raw}')."
        ));
    }

    Ok(StudioCommand::Cut {
        take,
        from_secs,
        to_secs,
        why,
        edited,
    })
}

fn parse_undo<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut by = None;
    let mut pos = Vec::new();

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token == "--agent" {
            by = Some(StudioCaller::Agent);
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio undo'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        } else {
            pos.push(token);
        }
    }

    if globals.help || globals.version {
        return Ok(StudioCommand::Help);
    }

    let got = pos.len();
    let [take]: [String; 1] = pos.try_into().map_err(|_| {
        let problem = if got < 1 {
            "is missing arguments"
        } else {
            "got too many arguments"
        };
        format!("'studio undo' {problem}. Usage: norse-voice-ctl studio undo <take> [--agent]")
    })?;

    if take.trim().is_empty() {
        return Err("'studio undo' needs a non-empty take id.".into());
    }

    Ok(StudioCommand::Undo { take, by })
}

fn parse_split_at<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut pos = Vec::new();
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio split-at'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        }
        pos.push(token);
    }
    if globals.help || globals.version {
        return Ok(StudioCommand::Help);
    }
    let got = pos.len();
    let [take, at_raw]: [String; 2] = pos.try_into().map_err(|_| {
        let problem = if got < 2 {
            "is missing arguments"
        } else {
            "got too many arguments"
        };
        format!("'studio split-at' {problem}. Usage: norse-voice-ctl studio split-at <take> <time>")
    })?;
    if take.trim().is_empty() {
        return Err("'studio split-at' needs a non-empty take id.".into());
    }
    let at_secs = parse_time_secs(&at_raw, "<time>")?;
    Ok(StudioCommand::SplitAt { take, at_secs })
}

/// Builds the IPC request for `studio split-at`: one split point, one undoable step.
pub fn build_split_request(take: String, at_secs: f64, rate: u32) -> Result<Request, String> {
    let at = secs_to_frame(at_secs, rate)?;
    Ok(Request::StudioAddTakeMarkers {
        take,
        markers: vec![StudioNewMarker {
            at_frame: at,
            label: "Split".into(),
            kind: StudioMarkerKind::Split,
        }],
        label: Some(format!("Split at {}", format_duration(at_secs))),
        by: StudioCaller::User,
    })
}

fn parse_rename<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut pos = Vec::new();
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio rename'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        }
        pos.push(token);
    }
    if globals.help || globals.version {
        return Ok(StudioCommand::Help);
    }
    let got = pos.len();
    let [take, name]: [String; 2] = pos.try_into().map_err(|_| {
        let problem = if got < 2 {
            "is missing arguments"
        } else {
            "got too many arguments (put a name with spaces in quotes)"
        };
        format!("'studio rename' {problem}. Usage: norse-voice-ctl studio rename <take> <name>")
    })?;
    if name.trim().is_empty() {
        return Err("'studio rename' needs a name that is not empty.".into());
    }
    Ok(StudioCommand::Rename { take, name })
}

fn parse_hit<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    const USAGE: &str = "Usage: norse-voice-ctl studio hit list <take> | remove <take> <n>... | \
                         restore <take> <n>... | undo <take>";
    let mut pos = Vec::new();
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio hit'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        }
        pos.push(token);
    }
    if globals.help || globals.version {
        return Ok(StudioCommand::Help);
    }
    let mut pos = pos.into_iter();
    let action = match pos.next().as_deref() {
        Some("list") => HitAction::List,
        Some("remove") => HitAction::Remove,
        Some("restore") => HitAction::Restore,
        Some("undo") => HitAction::Undo,
        Some(other) => return Err(format!("Unknown 'studio hit' command '{other}'. {USAGE}")),
        None => return Err(format!("'studio hit' needs a command. {USAGE}")),
    };
    let Some(take) = pos.next().filter(|t| !t.trim().is_empty()) else {
        return Err(format!("'studio hit' needs a take id. {USAGE}"));
    };
    let mut hits = Vec::new();
    for n in pos {
        match n.parse::<u32>() {
            Ok(v) if v >= 1 => hits.push(v),
            _ => {
                return Err(format!(
                    "'{n}' is not a hit number; hits are numbered from 1 as 'studio hit list' shows them."
                ));
            }
        }
    }
    let wants_hits = matches!(action, HitAction::Remove | HitAction::Restore);
    if wants_hits && hits.is_empty() {
        return Err(format!(
            "'studio hit' needs at least one hit number. {USAGE}"
        ));
    }
    if !wants_hits && !hits.is_empty() {
        return Err(format!("'studio hit' got too many arguments. {USAGE}"));
    }
    Ok(StudioCommand::Hit { action, take, hits })
}

/// `clean-gaps <take> [--pause <ms>] [--preview]`.
fn parse_clean_gaps<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    const USAGE: &str =
        "Usage: norse-voice-ctl studio clean-gaps <take> [--pause <ms>] [--preview]";
    let mut pos = Vec::new();
    let mut pause_ms = None;
    let mut preview = false;
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--pause", &mut args, "milliseconds")? {
            let ms = parse_ms(&val, "--pause")?;
            let (lo, hi) = nv_ipc::LINE_GAP_PAUSE_MS;
            if !(u64::from(lo)..=u64::from(hi)).contains(&ms) {
                return Err(format!("'--pause' must be {lo} to {hi} ms, not {ms}."));
            }
            pause_ms = Some(ms as u32);
        } else if token == "--preview" {
            preview = true;
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio clean-gaps'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        } else {
            pos.push(token);
        }
    }
    if globals.help || globals.version {
        return Ok(StudioCommand::Help);
    }
    match pos.as_slice() {
        [take] if !take.trim().is_empty() => Ok(StudioCommand::CleanGaps {
            take: take.clone(),
            pause_ms,
            preview,
        }),
        [] | [_] => Err(format!("'studio clean-gaps' needs a take id. {USAGE}")),
        _ => Err(format!(
            "'studio clean-gaps' got too many arguments. {USAGE}"
        )),
    }
}

/// Writes what `clean-gaps` found or did.
fn write_clean_gaps(
    out: &mut impl Write,
    result: &nv_ipc::StudioAnalysisResult,
    preview: bool,
    json: bool,
) -> io::Result<()> {
    if json {
        return json_line(out, result);
    }
    let summary = result
        .findings
        .iter()
        .find(|f| f.id == nv_ipc::LINE_GAPS_SUMMARY_ID)
        .map_or("", |f| f.detail.as_str());
    // Gaps (`g1`…) and line changes left as is (`u1`…); not the summary.
    for f in result
        .findings
        .iter()
        .filter(|f| f.id != nv_ipc::LINE_GAPS_SUMMARY_ID)
    {
        writeln!(out, "  {:<4} {}", f.id, f.detail)?;
    }
    match (&result.applied, preview) {
        (_, true) => writeln!(out, "Preview: {summary}. Nothing was changed."),
        (Some(_), false) => writeln!(
            out,
            "Cleaned {summary} as one step (undo with 'studio undo {}').",
            result.take
        ),
        (None, false) => writeln!(out, "Nothing needed changing ({summary})."),
    }
}

/// `chapters <take>`, `retake-chapter <take> <chapter> [--count-in <ms>]` and
/// `use-reading <take> <chapter> <reading>`.
fn parse_chapters<I: Iterator<Item = String>>(
    sub: &str,
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let usage = match sub {
        "chapters" => "chapters <take>",
        "retake-chapter" => "retake-chapter <take> <chapter> [--count-in <ms>]",
        _ => "use-reading <take> <chapter> <reading>",
    };
    let mut pos = Vec::new();
    let mut count_in_ms = None;
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if sub == "retake-chapter"
            && let Some(val) = take_flag_value(&token, "--count-in", &mut args, "milliseconds")?
        {
            count_in_ms = Some(parse_ms(&val, "--count-in")?);
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio {sub}'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        } else {
            pos.push(token);
        }
    }
    if globals.help || globals.version {
        return Ok(StudioCommand::Help);
    }
    let want = match sub {
        "chapters" => 1,
        "retake-chapter" => 2,
        _ => 3,
    };
    if pos.len() != want {
        let problem = if pos.len() < want {
            "is missing arguments"
        } else {
            "got too many arguments"
        };
        return Err(format!(
            "'studio {sub}' {problem}. Usage: norse-voice-ctl studio {usage}"
        ));
    }
    let number = |i: usize, what: &str| -> Result<u32, String> {
        pos[i]
            .parse::<u32>()
            .ok()
            .filter(|n| *n >= 1)
            .ok_or_else(|| {
                format!(
                    "'studio {sub}' needs a {what} number from 1, not '{}'.",
                    pos[i]
                )
            })
    };
    let take = pos[0].clone();
    if take.trim().is_empty() {
        return Err(format!("'studio {sub}' needs a non-empty take id."));
    }
    Ok(match sub {
        "chapters" => StudioCommand::Chapters { take },
        "retake-chapter" => StudioCommand::RetakeChapter {
            chapter: number(1, "chapter")?,
            take,
            count_in_ms,
        },
        _ => StudioCommand::UseReading {
            chapter: number(1, "chapter")?,
            reading: number(2, "reading")?,
            take,
        },
    })
}

fn parse_history<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut pos = Vec::new();

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio history'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        }
        pos.push(token);
    }

    if globals.help || globals.version {
        return Ok(StudioCommand::Help);
    }

    let got = pos.len();
    let [take]: [String; 1] = pos.try_into().map_err(|_| {
        let problem = if got < 1 {
            "is missing arguments"
        } else {
            "got too many arguments"
        };
        format!("'studio history' {problem}. Usage: norse-voice-ctl studio history <take>")
    })?;

    if take.trim().is_empty() {
        return Err("'studio history' needs a non-empty take id.".into());
    }

    Ok(StudioCommand::History { take })
}

fn parse_export<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut preset = None;
    let mut what = ExportWhat::Mix;
    let mut wait = false;
    let mut raw = false;
    let mut enhanced = false;
    let mut pos = Vec::new();

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--preset", &mut args, "a preset id")? {
            preset = Some(val);
        } else if let Some(val) = take_flag_value(
            &token,
            "--what",
            &mut args,
            "'mix', 'tracks', 'parts', or 'lines'",
        )? {
            what = parse_export_what(&val)?;
        } else if token == "--wait" {
            wait = true;
        } else if token == "--raw" {
            raw = true;
        } else if token == "--enhanced" {
            enhanced = true;
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio export'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        } else {
            pos.push(token);
        }
    }

    if globals.help || globals.version {
        return Ok(StudioCommand::Help);
    }

    let got = pos.len();
    let [take, out]: [String; 2] = pos.try_into().map_err(|_| {
        let problem = if got < 2 {
            "is missing arguments"
        } else {
            "got too many arguments"
        };
        format!(
            "'studio export' {problem}. Usage: norse-voice-ctl studio export <take> <out-dir-or-file> [--preset <id>] [--what mix|tracks|parts|lines] [--wait] [--raw|--enhanced]"
        )
    })?;

    if take.trim().is_empty() {
        return Err("'studio export' needs a non-empty take id.".into());
    }
    if raw && enhanced {
        return Err(
            "'studio export' takes '--raw' (Original) or '--enhanced' (edits with Enhance), not both."
                .into(),
        );
    }
    if out.trim().is_empty() {
        return Err("'studio export' needs a non-empty output path.".into());
    }

    Ok(StudioCommand::Export {
        take,
        out: PathBuf::from(out),
        preset,
        what,
        wait,
        raw,
        enhanced,
    })
}

fn parse_delete_take<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut yes = false;
    let mut pos: Vec<String> = Vec::new();

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token == "--yes" {
            yes = true;
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio delete-take'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        } else {
            pos.push(token);
        }
    }

    if globals.help || globals.version {
        return Ok(StudioCommand::Help);
    }

    let got = pos.len();
    let [take]: [String; 1] = pos.try_into().map_err(|_| {
        let problem = if got == 0 {
            "is missing <take>"
        } else {
            "got too many arguments"
        };
        format!(
            "'studio delete-take' {problem}. Usage: norse-voice-ctl studio delete-take <take> --yes"
        )
    })?;

    if take.trim().is_empty() {
        return Err("'studio delete-take' needs a non-empty take id.".into());
    }

    Ok(StudioCommand::DeleteTake { take, yes })
}

// Shared `take_flag_value` and `parse_ms` live in `crate::args`.

fn parse_preroll(raw: &str) -> Result<f32, String> {
    raw.trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && (0.0..=10.0).contains(v))
        .ok_or_else(|| {
            format!("'{raw}' is not a valid pre-roll. Use a number of seconds from 0 to 10.")
        })
}

fn parse_auto_pause<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut tx_dropout = None;
    let mut silence_secs = None;
    let mut script_end = None;

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--tx-dropout", &mut args, "'on' or 'off'")? {
            tx_dropout = Some(parse_on_off(&val, "--tx-dropout")?);
        } else if let Some(val) =
            take_flag_value(&token, "--script-end", &mut args, "'on' or 'off'")?
        {
            script_end = Some(parse_on_off(&val, "--script-end")?);
        } else if let Some(val) = take_flag_value(
            &token,
            "--silence",
            &mut args,
            "seconds (10 to 300) or 'off'",
        )? {
            silence_secs = Some(parse_silence_secs(&val)?);
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'studio auto-pause'. Run 'norse-voice-ctl studio --help' to see the options."
            ));
        } else {
            return Err(format!(
                "'studio auto-pause' takes no positional arguments, but got '{token}'."
            ));
        }
    }

    Ok(StudioCommand::AutoPause {
        tx_dropout,
        silence_secs,
        script_end,
    })
}

fn parse_on_off(raw: &str, flag: &str) -> Result<bool, String> {
    crate::args::parse_bool_word(raw)
        .ok_or_else(|| format!("'{raw}' is not valid for '{flag}'. Use 'on' or 'off'."))
}

fn parse_silence_secs(raw: &str) -> Result<Option<u32>, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if matches!(trimmed.as_str(), "off" | "no" | "false" | "none") {
        return Ok(None);
    }
    trimmed
        .parse::<u32>()
        .ok()
        .filter(|v| (10..=300).contains(v))
        .map(Some)
        .ok_or_else(|| {
            format!("'{raw}' is not valid for '--silence'. Use 10 to 300 seconds, or 'off'.")
        })
}

fn parse_resume_mode(raw: &str) -> Result<ResumeMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "here" => Ok(ResumeMode::Here),
        "pick-up" => Ok(ResumeMode::PickUp),
        _ => Err(format!(
            "'{raw}' is not a valid resume mode. Use 'here' or 'pick-up'."
        )),
    }
}

fn parse_export_what(raw: &str) -> Result<ExportWhat, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mix" => Ok(ExportWhat::Mix),
        "tracks" => Ok(ExportWhat::Tracks),
        "parts" => Ok(ExportWhat::Parts),
        "lines" => Ok(ExportWhat::Lines),
        _ => Err(format!(
            "'{raw}' is not a valid export scope. Use 'mix', 'tracks', 'parts', or 'lines'."
        )),
    }
}

/// Parses a non-negative timestamp (`1.5`, `mm:ss.mmm`, or `hh:mm:ss.mmm`) into seconds.
pub fn parse_time_secs(raw: &str, arg_name: &str) -> Result<f64, String> {
    let invalid = || {
        format!(
            "{arg_name} must be non-negative seconds (for example 1.5), mm:ss.mmm, or hh:mm:ss.mmm (got '{raw}')."
        )
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with(['-', '+']) {
        return Err(invalid());
    }
    if !trimmed.contains(':') {
        return trimmed
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(invalid);
    }
    let parse_uint = |part: &str| -> Result<u64, String> {
        if part.is_empty() || part.starts_with(['-', '+']) {
            return Err(invalid());
        }
        part.parse::<u64>().map_err(|_| invalid())
    };
    let parse_sub_minute = |part: &str| -> Result<f64, String> {
        if part.is_empty() || part.starts_with(['-', '+']) {
            return Err(invalid());
        }
        part.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && (0.0..60.0).contains(v))
            .ok_or_else(invalid)
    };
    let parts: Vec<&str> = trimmed.split(':').collect();
    match parts.as_slice() {
        [mm, ss] => {
            let m = parse_uint(mm)?;
            let s = parse_sub_minute(ss)?;
            Ok((m as f64) * 60.0 + s)
        }
        [hh, mm, ss] => {
            let h = parse_uint(hh)?;
            let m = parse_uint(mm)
                .ok()
                .filter(|v| *v < 60)
                .ok_or_else(invalid)?;
            let s = parse_sub_minute(ss)?;
            Ok((h as f64) * 3600.0 + (m as f64) * 60.0 + s)
        }
        _ => Err(invalid()),
    }
}

/// Converts non-negative seconds at `rate` Hz to the nearest frame.
pub fn secs_to_frame(secs: f64, rate: u32) -> Result<u64, String> {
    if rate == 0 {
        return Err(
            "Take has no sample rate yet, so timestamps cannot be converted to frames.".into(),
        );
    }
    if !secs.is_finite() || secs < 0.0 {
        return Err("Timestamp must be a non-negative finite number of seconds.".into());
    }
    let scaled = (secs * f64::from(rate)).round();
    if !scaled.is_finite() || scaled > u64::MAX as f64 {
        return Err("Timestamp is too large to represent as a frame number.".into());
    }
    Ok(if scaled <= 0.0 { 0 } else { scaled as u64 })
}

/// Builds the IPC request for `studio record`. Always requests confirmation (`StudioRequestStart`).
pub fn build_record_request(
    sources: Vec<String>,
    title: Option<String>,
    count_in_ms: Option<u64>,
) -> Request {
    Request::StudioRequestStart {
        name: title,
        sources,
        count_in_secs: count_in_ms.map(|ms| ms as f32 / 1000.0),
    }
}

/// Builds the IPC request for `studio pause`.
pub fn build_pause_request() -> Request {
    Request::StudioPause {
        by: StudioCaller::User,
        reason: None,
    }
}

/// Builds the IPC request for `studio resume`. Always requests confirmation (`StudioRequestResume`).
///
/// `pick_up_from` is required for [`ResumeMode::PickUp`]; see [`pick_up_point`].
pub fn build_resume_request(
    mode: ResumeMode,
    pick_up_from: Option<u64>,
    preroll_secs: f32,
) -> Request {
    Request::StudioRequestResume {
        mode,
        pick_up_from,
        preroll_secs,
    }
}

/// Where "pick up" goes back to: the start of the active teleprompter line's latest take when it
/// is before `position`, else the last marker before `position`. Same rule as the app.
pub fn pick_up_point(
    detail: &StudioTakeDetail,
    active_line: Option<&str>,
    position: u64,
) -> Option<(u64, &'static str)> {
    if let Some(line) = active_line
        && let Some(start) = detail
            .line_takes
            .iter()
            .find(|g| g.line_id == line)
            .and_then(|g| g.takes.last())
            .map(|t| t.from_frame)
            .filter(|&f| f < position)
    {
        return Some((start, "start of the line"));
    }
    detail
        .markers
        .iter()
        .map(|m| m.frame)
        .filter(|&f| f < position)
        .max()
        .map(|f| (f, "last marker"))
}

/// Maps a position on the edited timeline (what the app shows) to raw recording frames.
///
/// A start (`is_end == false`) that falls exactly where a cut begins lands after that cut; an end
/// stays before it.
pub fn edited_to_raw_frame(cuts: &[StudioCut], edited: u64, is_end: bool) -> u64 {
    let mut sorted: Vec<(u64, u64)> = cuts
        .iter()
        .filter(|c| c.to > c.from)
        .map(|c| (c.from, c.to))
        .collect();
    sorted.sort_unstable();
    let mut raw = edited;
    for (from, to) in sorted {
        let reached = if is_end { raw > from } else { raw >= from };
        if reached {
            raw = raw.saturating_add(to - from);
        }
    }
    raw
}

/// Builds the IPC request that changes the auto-pause rules, keeping what is not named.
pub fn build_auto_pause_request(
    current: AutoPauseConfig,
    tx_dropout: Option<bool>,
    silence_secs: Option<Option<u32>>,
    script_end: Option<bool>,
) -> Request {
    Request::StudioSetAutoPause {
        config: AutoPauseConfig {
            tx_dropout: tx_dropout.unwrap_or(current.tx_dropout),
            silence_secs: silence_secs.unwrap_or(current.silence_secs),
            script_end: script_end.unwrap_or(current.script_end),
        },
    }
}

/// One line per rule for `studio auto-pause`.
pub fn format_auto_pause(config: &AutoPauseConfig) -> String {
    let on_off = |b: bool| if b { "on" } else { "off" };
    let silence = config
        .silence_secs
        .map_or_else(|| "off".to_owned(), |s| format!("after {s} s"));
    format!(
        "Pause when a transmitter drops out: {}\nPause after long silence: {silence}\nPause at the end of the script: {}\nPausing before the computer sleeps is always on.\n",
        on_off(config.tx_dropout),
        on_off(config.script_end),
    )
}

/// Builds the IPC request for `studio stop`.
pub fn build_stop_request() -> Request {
    Request::StudioStop {
        by: StudioCaller::User,
    }
}

/// Builds the IPC request for `studio marker` at the current recording position.
pub fn build_record_marker_request(label: Option<String>) -> Request {
    Request::StudioRecordMarker {
        label,
        kind: StudioMarkerKind::User,
        by: StudioCaller::User,
    }
}

/// Converts milliseconds at `rate` Hz to frames (saturating on overflow).
pub fn frame_from_ms(ms: u64, rate: u32) -> Option<u64> {
    if rate == 0 {
        return None;
    }
    Some(ms.saturating_mul(u64::from(rate)) / 1000)
}

/// Builds a `StudioAddTakeMarker` request for `studio marker --at-ms`.
pub fn build_take_marker_request(
    take: String,
    ms: u64,
    rate: u32,
    label: Option<String>,
) -> Result<Request, String> {
    let at_frame = frame_from_ms(ms, rate).ok_or_else(|| {
        "Take has no sample rate yet, so --at-ms cannot be converted.".to_string()
    })?;
    Ok(build_take_marker_frame_request(take, at_frame, label))
}

/// Builds a `StudioAddTakeMarker` request at a raw frame.
pub fn build_take_marker_frame_request(
    take: String,
    at_frame: u64,
    label: Option<String>,
) -> Request {
    Request::StudioAddTakeMarker {
        take,
        at_frame,
        label,
        kind: StudioMarkerKind::User,
        by: StudioCaller::User,
    }
}

/// Builds the IPC request for `studio retake`.
pub fn build_retake_request() -> Request {
    Request::StudioRetakeLine {
        by: StudioCaller::User,
    }
}

/// Builds the IPC request for `studio cut`, converting seconds to frames at `rate` Hz.
pub fn build_cut_request(
    take: String,
    from_secs: f64,
    to_secs: f64,
    rate: u32,
    why: Option<String>,
) -> Result<Request, String> {
    let from = secs_to_frame(from_secs, rate)?;
    let to = secs_to_frame(to_secs, rate)?;
    if from >= to {
        return Err(format!(
            "Cut end frame ({to}) must be after start frame ({from}) at {rate} Hz."
        ));
    }
    Ok(Request::StudioEditApply {
        take,
        ops: vec![StudioEditOp::Cut {
            from,
            to,
            why: why.unwrap_or_else(|| "you".into()),
        }],
        by: StudioCaller::User,
        label: format!(
            "Cut {}-{}",
            format_duration(from_secs),
            format_duration(to_secs)
        ),
        expect_version: None,
    })
}

/// Builds the IPC request for `studio undo`.
pub fn build_undo_request(take: String, by: Option<StudioCaller>) -> Request {
    Request::StudioEditUndo {
        take,
        by,
        expect_version: None,
    }
}

/// Builds the IPC request for `studio history`.
pub fn build_history_request(take: String) -> Request {
    Request::StudioEditHistory { take }
}

/// Infers an [`ExportFormatSpec`] from an output file extension when no `--preset` was specified.
pub fn infer_export_format(path: &Path) -> Option<ExportFormatSpec> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "wav" => Some(ExportFormatSpec::Wav { bits: 24 }),
        "bwf" => Some(ExportFormatSpec::Bwf { bits: 24 }),
        "aiff" | "aif" => Some(ExportFormatSpec::Aiff { bits: 24 }),
        "caf" => Some(ExportFormatSpec::Caf { bits: 24 }),
        "flac" => Some(ExportFormatSpec::Flac { bits: 24 }),
        "alac" => Some(ExportFormatSpec::Alac),
        "mp3" => Some(ExportFormatSpec::Mp3 { kbps: 192 }),
        "opus" => Some(ExportFormatSpec::Opus { kbps: 128 }),
        "ogg" => Some(ExportFormatSpec::Vorbis { kbps: 192 }),
        "m4a" => Some(ExportFormatSpec::Aac { kbps: 192 }),
        _ => None,
    }
}

/// Resolves `<out-dir-or-file>` into `(target_dir, format_override)` for `StudioExportStart`.
///
/// Existing directories and paths without a known audio file extension are passed as `target_dir`
/// directly. Paths with a known audio extension use their parent directory (`"."` when bare) and
/// infer `format` when no `--preset` was given.
pub fn resolve_export_target(
    out: &Path,
    preset: Option<&str>,
) -> (PathBuf, Option<ExportFormatSpec>) {
    if out.is_dir() {
        return (out.to_path_buf(), None);
    }
    if let Some(spec) = infer_export_format(out) {
        let dir = match out.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let format = if preset.is_some() { None } else { Some(spec) };
        return (dir, format);
    }
    (out.to_path_buf(), None)
}

/// Builds the IPC request for `studio export`.
pub fn build_export_request(
    take: String,
    out: &Path,
    preset: Option<String>,
    what: ExportWhat,
    edited: bool,
) -> Request {
    let (target_dir, format) = resolve_export_target(out, preset.as_deref());
    // A file path with a known audio extension names the result: `./x/episode.mp3` is `episode`.
    let base_name = if infer_export_format(out).is_some() && !out.is_dir() {
        out.file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    } else {
        None
    };
    Request::StudioExportStart {
        take,
        preset,
        format,
        what,
        target_dir: Some(target_dir),
        edited,
        by: StudioCaller::User,
        base_name,
        conflict: None,
        tracks: None,
        range: None,
        split_at_pauses: false,
        loudness_override: None,
        chapter_timestamps: false,
        enhanced: false,
    }
}

/// Runs a `studio` command against an open [`Client`].
pub fn run_studio(
    cmd: StudioCommand,
    client: &mut Client,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    match cmd {
        StudioCommand::Status => match client.call(&Request::StudioStatus)? {
            Response::StudioStatus { status } => write_studio_status(out, &status, json),
            other => unexpected(other),
        },
        StudioCommand::Record {
            sources,
            title,
            count_in_ms,
        } => {
            let req = build_record_request(sources, title, count_in_ms);
            match client.call(&req)? {
                Response::StudioPending { pending } => write_pending(out, &pending, json),
                other => unexpected(other),
            }
        }
        StudioCommand::Pause => match client.call(&build_pause_request())? {
            Response::StudioTransport { status } => {
                if json {
                    json_line(out, &status)
                } else {
                    writeln!(out, "{}", format_transport_change("Paused", &status))
                }
            }
            other => unexpected(other),
        },
        StudioCommand::Resume { mode, preroll_secs } => {
            let pick_up_from = if mode == ResumeMode::PickUp {
                Some(find_pick_up_frame(client)?)
            } else {
                None
            };
            match client.call(&build_resume_request(mode, pick_up_from, preroll_secs))? {
                Response::StudioPending { pending } => write_pending(out, &pending, json),
                other => unexpected(other),
            }
        }
        StudioCommand::Stop => match client.call(&build_stop_request())? {
            Response::StudioTransport { status } => {
                if json {
                    json_line(out, &status)
                } else {
                    writeln!(out, "{}", format_transport_change("Stopped", &status))
                }
            }
            other => unexpected(other),
        },
        StudioCommand::Marker {
            label,
            at_ms,
            edited,
        } => {
            let req = match at_ms {
                None => build_record_marker_request(label),
                Some(ms) => {
                    let status = match client.call(&Request::StudioStatus)? {
                        Response::StudioStatus { status } => status,
                        other => return unexpected(other),
                    };
                    let take = status.take_id.ok_or_else(|| {
                        io::Error::other(format!(
                            "No active or recent take to place a marker at {ms} ms. Start or open a take first."
                        ))
                    })?;
                    let rate = if status.rate > 0 {
                        status.rate
                    } else {
                        match client.call(&Request::StudioGetTake { take: take.clone() })? {
                            Response::StudioTake { take } => take.summary.rate,
                            other => return unexpected(other),
                        }
                    };
                    if edited {
                        let at = frame_from_ms(ms, rate).ok_or_else(|| {
                            io::Error::other(
                                "Take has no sample rate yet, so --at-ms cannot be converted.",
                            )
                        })?;
                        let cuts = take_cuts(client, &take)?;
                        build_take_marker_frame_request(
                            take,
                            edited_to_raw_frame(&cuts, at, false),
                            label,
                        )
                    } else {
                        build_take_marker_request(take, ms, rate, label)
                            .map_err(io::Error::other)?
                    }
                }
            };
            match client.call(&req)? {
                Response::StudioMarkerAdded { marker } => write_marker(out, &marker, json),
                other => unexpected(other),
            }
        }
        StudioCommand::Retake { line } => {
            if let Some(ref line_id) = line {
                let state = match client.call(&Request::StudioPrompterStatus)? {
                    Response::StudioPrompter { state } => state,
                    other => return unexpected(other),
                };
                if !state.loaded {
                    return Err(io::Error::other(format!(
                        "No script is loaded, so line '{line_id}' cannot be marked for retake."
                    )));
                }
                if state.line_id.as_deref() != Some(line_id.as_str()) {
                    return Err(io::Error::other(format!(
                        "Line '{line_id}' is not the active teleprompter line (active: {}). IPC v4 'studio-retake-line' only marks the active line.",
                        state.line_id.as_deref().unwrap_or("none")
                    )));
                }
            }
            match client.call(&build_retake_request())? {
                Response::StudioPrompter { state } => write_prompter_retake(out, &state, json),
                other => unexpected(other),
            }
        }
        StudioCommand::Cut {
            take,
            from_secs,
            to_secs,
            why,
            edited,
        } => {
            let detail = match client.call(&Request::StudioGetTake { take: take.clone() })? {
                Response::StudioTake { take } => take,
                other => return unexpected(other),
            };
            let rate = detail.summary.rate;
            let (from_secs, to_secs) = if edited {
                let from = secs_to_frame(from_secs, rate).map_err(io::Error::other)?;
                let to = secs_to_frame(to_secs, rate).map_err(io::Error::other)?;
                let cuts = &detail.edits.cuts;
                let raw_from = edited_to_raw_frame(cuts, from, false);
                let raw_to = edited_to_raw_frame(cuts, to, true);
                (
                    raw_from as f64 / f64::from(rate),
                    raw_to as f64 / f64::from(rate),
                )
            } else {
                (from_secs, to_secs)
            };
            let req =
                build_cut_request(take, from_secs, to_secs, rate, why).map_err(io::Error::other)?;
            match client.call(&req)? {
                Response::StudioEditApplied { take, applied } => {
                    write_edit_applied(out, "Cut", &take, &applied, Some(rate), json)
                }
                other => unexpected(other),
            }
        }
        StudioCommand::Undo { take, by } => match client.call(&build_undo_request(take, by))? {
            Response::StudioEditApplied { take, applied } => {
                write_edit_applied(out, "Undid", &take, &applied, None, json)
            }
            other => unexpected(other),
        },
        StudioCommand::History { take } => match client.call(&build_history_request(take))? {
            Response::StudioEditHistory {
                take,
                version,
                cursor,
                steps,
                state,
            } => write_edit_history(out, &take, version, cursor, &steps, &state, json),
            other => unexpected(other),
        },
        StudioCommand::AutoPause {
            tx_dropout,
            silence_secs,
            script_end,
        } => {
            let status = match client.call(&Request::StudioStatus)? {
                Response::StudioStatus { status } => status,
                other => return unexpected(other),
            };
            let status = if tx_dropout.is_none() && silence_secs.is_none() && script_end.is_none() {
                status
            } else {
                let req = build_auto_pause_request(
                    status.auto_pause_config,
                    tx_dropout,
                    silence_secs,
                    script_end,
                );
                match client.call(&req)? {
                    Response::StudioStatus { status } => status,
                    other => return unexpected(other),
                }
            };
            if json {
                json_line(out, &status.auto_pause_config)
            } else {
                write!(out, "{}", format_auto_pause(&status.auto_pause_config))
            }
        }
        StudioCommand::ExportPresets => match client.call(&Request::StudioExportPresets)? {
            Response::StudioExportPresets { presets } => {
                if json {
                    json_line(out, &presets)
                } else {
                    write!(out, "{}", format_export_presets(&presets))
                }
            }
            other => unexpected(other),
        },
        StudioCommand::Export {
            take,
            out: target_out,
            preset,
            what,
            wait,
            raw,
            enhanced,
        } => {
            let mut req = build_export_request(take, &target_out, preset.clone(), what, !raw);
            if let Request::StudioExportStart { enhanced: e, .. } = &mut req {
                *e = enhanced;
            }
            if let Request::StudioExportStart {
                target_dir: Some(dir),
                ..
            } = &mut req
                && dir.is_relative()
                && let Ok(cwd) = std::env::current_dir()
            {
                *dir = cwd.join(&*dir);
            }
            let mut job = match client.call(&req)? {
                Response::StudioExportJob { job } => job,
                Response::Error { message } => {
                    let msg = if preset.is_some() && message.contains("Unknown export preset") {
                        format!(
                            "{message} Run 'norse-voice-ctl studio export-presets' to see available presets."
                        )
                    } else {
                        message
                    };
                    return Err(io::Error::other(msg));
                }
                other => return unexpected(other),
            };
            if wait {
                job = wait_for_export(client, job)?;
            }
            write_export_job(out, &job, json)?;
            match job.state {
                ExportJobState::Failed => {
                    Err(io::Error::other(job.error.unwrap_or_else(|| {
                        format!("Export job '{}' failed.", job.job_id)
                    })))
                }
                ExportJobState::Cancelled if wait => Err(io::Error::other(format!(
                    "Export job '{}' was cancelled.",
                    job.job_id
                ))),
                _ => Ok(()),
            }
        }
        StudioCommand::Chapters { take } => {
            match client.call(&Request::StudioListChapters { take })? {
                Response::StudioChapters { take, chapters } => {
                    if json {
                        return json_line(out, &chapters);
                    }
                    if chapters.is_empty() {
                        return writeln!(out, "Take '{take}' has no chapters.");
                    }
                    for ch in &chapters {
                        writeln!(
                            out,
                            "{:>2}  {}  {}  ({})",
                            ch.number,
                            clock(ch.from_frame as f64 / ch_rate(ch)),
                            ch.name,
                            readings_text(ch)
                        )?;
                    }
                    Ok(())
                }
                other => unexpected(other),
            }
        }
        StudioCommand::RetakeChapter {
            take,
            chapter,
            count_in_ms,
        } => {
            // Like 'studio record': only ever a request the person confirms in the app.
            let req = Request::StudioRequestRetakeChapter {
                take,
                chapter,
                count_in_secs: count_in_ms.map(|ms| ms as f32 / 1000.0),
            };
            match client.call(&req)? {
                Response::StudioPending { pending } => write_pending(out, &pending, json),
                other => unexpected(other),
            }
        }
        StudioCommand::CleanGaps {
            take,
            pause_ms,
            preview,
        } => match client.call(&Request::StudioAnalyse {
            take,
            kind: nv_ipc::StudioAnalysisKind::CleanLineGaps {
                pause_ms: pause_ms.unwrap_or(nv_ipc::DEFAULT_LINE_GAP_PAUSE_MS),
                preview,
                skip_ids: Vec::new(),
            },
            by: StudioCaller::User,
            expect_version: None,
        })? {
            Response::StudioAnalysis { result } => write_clean_gaps(out, &result, preview, json),
            other => unexpected(other),
        },
        StudioCommand::UseReading {
            take,
            chapter,
            reading,
        } => match client.call(&Request::StudioChooseChapterReading {
            take,
            chapter,
            reading,
            by: StudioCaller::User,
            expect_version: None,
        })? {
            Response::StudioEditApplied { applied, .. } => {
                if json {
                    json_line(out, &applied)
                } else {
                    writeln!(out, "{} (undo with 'studio undo').", applied.label)
                }
            }
            other => unexpected(other),
        },
        StudioCommand::SplitAt { take, at_secs } => {
            let detail = match client.call(&Request::StudioGetTake { take: take.clone() })? {
                Response::StudioTake { take } => take,
                other => return unexpected(other),
            };
            let rate = detail.summary.rate;
            let at = secs_to_frame(at_secs, rate).map_err(io::Error::other)?;
            if at == 0 || at >= detail.summary.frames {
                return Err(io::Error::other(
                    "The split point must be inside the take (after its start, before its end).",
                ));
            }
            let req = build_split_request(take, at_secs, rate).map_err(io::Error::other)?;
            match client.call(&req)? {
                Response::StudioEditApplied { take, applied } => {
                    write_edit_applied(out, "Split", &take, &applied, Some(rate), json)
                }
                other => unexpected(other),
            }
        }
        StudioCommand::Rename { take, name } => match client.call(&Request::StudioRenameTake {
            take: take.clone(),
            name,
        })? {
            Response::StudioTake { take: detail } => {
                if json {
                    json_line(out, &detail.summary)
                } else {
                    writeln!(
                        out,
                        "Renamed take '{}' to \"{}\". The folder and files are unchanged.",
                        detail.summary.id, detail.summary.name
                    )
                }
            }
            other => unexpected(other),
        },
        StudioCommand::ApplyEffect(cmd) => crate::voice_fx_apply::run(cmd, client, json, out),
        StudioCommand::Hit { action, take, hits } => run_hit(client, action, take, hits, json, out),
        StudioCommand::DeleteTake { take, yes } => {
            if !yes {
                return Err(io::Error::other(format!(
                    "Refusing to move take '{take}' to Trash without --yes. Pass --yes to confirm."
                )));
            }
            match client.call(&Request::StudioTrashTake {
                take: take.clone(),
                permanent: false,
            })? {
                Response::StudioTakeRemoved {
                    take,
                    trash_path,
                    trash_entry,
                    permanent,
                } => {
                    if json {
                        #[derive(Serialize)]
                        struct DeleteTakeJson<'a> {
                            take: &'a str,
                            trash_path: Option<&'a PathBuf>,
                            trash_entry: Option<&'a str>,
                            permanent: bool,
                        }
                        json_line(
                            out,
                            &DeleteTakeJson {
                                take: &take,
                                trash_path: trash_path.as_ref(),
                                trash_entry: trash_entry.as_deref(),
                                permanent,
                            },
                        )
                    } else if let Some(path) = trash_path {
                        writeln!(out, "Moved take '{take}' to Trash ({}).", path.display())
                    } else {
                        writeln!(out, "Removed take '{take}'.")
                    }
                }
                Response::StudioTrashUnavailable { take, reason } => {
                    Err(io::Error::other(format!(
                        "Trash is unavailable for take '{take}': {reason}. Nothing was deleted."
                    )))
                }
                other => unexpected(other),
            }
        }
        StudioCommand::Help => {
            write!(out, "{STUDIO_HELP}")?;
            Ok(())
        }
    }
}

/// The cuts of `take`, for converting edited time to raw time.
fn take_cuts(client: &mut Client, take: &str) -> io::Result<Vec<StudioCut>> {
    match client.call(&Request::StudioGetTake {
        take: take.to_owned(),
    })? {
        Response::StudioTake { take } => Ok(take.edits.cuts),
        other => unexpected(other),
    }
}

/// Finds the frame "pick up" goes back to on the paused take.
fn find_pick_up_frame(client: &mut Client) -> io::Result<u64> {
    let status = match client.call(&Request::StudioStatus)? {
        Response::StudioStatus { status } => status,
        other => return unexpected(other),
    };
    let take = status.take_id.clone().ok_or_else(|| {
        io::Error::other("There is no take to pick up from. Start a recording first.")
    })?;
    let detail = match client.call(&Request::StudioGetTake { take })? {
        Response::StudioTake { take } => take,
        other => return unexpected(other),
    };
    let line = match client.call(&Request::StudioPrompterStatus)? {
        Response::StudioPrompter { state } if state.loaded => state.line_id,
        _ => None,
    };
    pick_up_point(&detail, line.as_deref(), status.position_frames)
        .map(|(frame, _)| frame)
        .ok_or_else(|| {
            io::Error::other(
                "Nothing to pick up from: add a marker first (norse-voice-ctl studio marker), or use '--mode here'.",
            )
        })
}

fn wait_for_export(client: &mut Client, mut job: ExportJobStatus) -> io::Result<ExportJobStatus> {
    let deadline = Instant::now() + EXPORT_WAIT_TIMEOUT;
    while matches!(job.state, ExportJobState::Queued | ExportJobState::Running) {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "Timed out waiting for export job '{}' after {} s.",
                    job.job_id,
                    EXPORT_WAIT_TIMEOUT.as_secs()
                ),
            ));
        }
        thread::sleep(EXPORT_POLL_INTERVAL);
        job = match client.call(&Request::StudioExportStatus {
            job_id: job.job_id.clone(),
        })? {
            Response::StudioExportJob { job } => job,
            other => return unexpected(other),
        };
    }
    Ok(job)
}

fn write_studio_status(out: &mut impl Write, status: &StudioStatus, json: bool) -> io::Result<()> {
    if json {
        return json_line(out, status);
    }
    write!(out, "{}", format_studio_status(status))
}

fn write_pending(
    out: &mut impl Write,
    pending: &PendingConfirmation,
    json: bool,
) -> io::Result<()> {
    if json {
        return json_line(out, pending);
    }
    writeln!(out, "{}", format_pending_line(pending))
}

fn write_marker(out: &mut impl Write, marker: &StudioMarker, json: bool) -> io::Result<()> {
    if json {
        return json_line(out, marker);
    }
    if marker.label.is_empty() {
        writeln!(out, "Marker {} added at frame {}.", marker.id, marker.frame)
    } else {
        writeln!(
            out,
            "Marker {} '{}' added at frame {}.",
            marker.id, marker.label, marker.frame
        )
    }
}

fn write_prompter_retake(
    out: &mut impl Write,
    state: &PrompterState,
    json: bool,
) -> io::Result<()> {
    if json {
        return json_line(out, state);
    }
    let line = state
        .line_id
        .as_deref()
        .map(|id| format!("line {id}"))
        .unwrap_or_else(|| format!("line {}", state.line_index + 1));
    writeln!(
        out,
        "Retake marked on {line} (take {}).",
        state.current_take_no
    )
}

fn write_export_job(out: &mut impl Write, job: &ExportJobStatus, json: bool) -> io::Result<()> {
    if json {
        return json_line(out, job);
    }
    write!(out, "{}", format_export_job(job))
}

#[derive(Serialize)]
struct EditAppliedJson<'a> {
    take: &'a str,
    version: u64,
    step: u64,
    by: StudioCaller,
    label: &'a str,
    edited_frames: u64,
}

fn write_edit_applied(
    out: &mut impl Write,
    action: &str,
    take: &str,
    applied: &StudioEditApplied,
    rate: Option<u32>,
    json: bool,
) -> io::Result<()> {
    if json {
        return json_line(
            out,
            &EditAppliedJson {
                take,
                version: applied.version,
                step: applied.step,
                by: applied.by,
                label: &applied.label,
                edited_frames: applied.edited_frames,
            },
        );
    }
    writeln!(out, "{}", format_edit_applied(action, take, applied, rate))
}

#[derive(Serialize)]
struct EditHistoryStepJson<'a> {
    id: u64,
    by: StudioCaller,
    label: &'a str,
    time: &'a str,
    change_count: usize,
    undone: bool,
}

#[derive(Serialize)]
struct EditHistoryJson<'a> {
    take: &'a str,
    version: u64,
    cursor: usize,
    steps: Vec<EditHistoryStepJson<'a>>,
    state: &'a StudioEditState,
}

fn write_edit_history(
    out: &mut impl Write,
    take: &str,
    version: u64,
    cursor: usize,
    steps: &[StudioEditStep],
    state: &StudioEditState,
    json: bool,
) -> io::Result<()> {
    if json {
        let applied_count = cursor.min(steps.len());
        let json_steps = steps
            .iter()
            .enumerate()
            .map(|(idx, s)| EditHistoryStepJson {
                id: s.id,
                by: s.by,
                label: &s.label,
                time: &s.time,
                change_count: s.change_count,
                undone: idx >= applied_count,
            })
            .collect();
        return json_line(
            out,
            &EditHistoryJson {
                take,
                version,
                cursor,
                steps: json_steps,
                state,
            },
        );
    }
    write!(
        out,
        "{}",
        format_edit_history(take, version, cursor, steps, state)
    )
}

/// Formats [`StudioEditApplied`] for people.
pub fn format_edit_applied(
    action: &str,
    take: &str,
    applied: &StudioEditApplied,
    rate: Option<u32>,
) -> String {
    let edited = match rate {
        Some(r) if r > 0 => format!(
            "{} ({} frames)",
            format_duration(applied.edited_frames as f64 / f64::from(r)),
            applied.edited_frames
        ),
        _ => format!("{} frames", applied.edited_frames),
    };
    format!(
        "{action} on '{take}': {} (step #{}, by {}, v{}, edited {edited}).",
        applied.label,
        applied.step,
        word(&applied.by),
        applied.version
    )
}

/// Formats edit history steps and status for people.
pub fn format_edit_history(
    take: &str,
    version: u64,
    cursor: usize,
    steps: &[StudioEditStep],
    state: &StudioEditState,
) -> String {
    let applied_count = cursor.min(steps.len());
    let undone_count = steps.len().saturating_sub(applied_count);
    let mut out = format!(
        "Edit history for '{take}' (v{version}, {applied_count} applied, {undone_count} undone, {} edited frames):\n",
        state.edited_frames
    );
    if steps.is_empty() {
        out.push_str("  (no edit steps)\n");
        return out;
    }
    for (idx, step) in steps.iter().enumerate() {
        let status = if idx < applied_count {
            "[applied] "
        } else {
            "[undone]  "
        };
        let author = word(&step.by);
        out.push_str(&format!(
            "  #{:<3} {status} {}  {:<9}  {}\n",
            step.id, step.time, author, step.label
        ));
    }
    out
}

/// Formats available export presets for people.
pub fn format_export_presets(presets: &[ExportPresetSummary]) -> String {
    if presets.is_empty() {
        return "No export presets available.\n".into();
    }
    let id_width = presets.iter().map(|p| p.id.len()).max().unwrap_or(0);
    let mut out = String::new();
    for p in presets {
        let mut tags = vec![p.format.clone()];
        if let (Some(stereo), Some(mono)) = (p.target_lufs_stereo, p.target_lufs_mono) {
            if (stereo - mono).abs() < 0.05 {
                tags.push(format!("{stereo:.1} LUFS"));
            } else {
                tags.push(format!("stereo {stereo:.1} / mono {mono:.1} LUFS"));
            }
        } else if let Some(stereo) = p.target_lufs_stereo {
            tags.push(format!("{stereo:.1} LUFS"));
        }
        if let Some(ceiling) = p.ceiling_dbtp {
            tags.push(format!("max {ceiling:.1} dBTP"));
        }
        if p.per_track {
            tags.push("per track".into());
        }
        if !p.available {
            tags.push(if p.needs_ffmpeg {
                "unavailable (needs ffmpeg)".into()
            } else {
                "unavailable".into()
            });
        }
        out.push_str(&format!(
            "  {:<id_width$}  {}  [{}]\n",
            p.id,
            p.name,
            tags.join(", ")
        ));
    }
    out
}

/// Formats [`StudioStatus`] for people.
pub fn format_studio_status(s: &StudioStatus) -> String {
    let mut out = format!("Studio: {}", word(&s.state));
    if let Some(id) = &s.take_id {
        match &s.take_name {
            Some(name) if name != id => out.push_str(&format!("  take '{name}' ({id})")),
            _ => out.push_str(&format!("  take {id}")),
        }
    }
    if !matches!(s.state, StudioTransportState::Idle) || s.position_frames > 0 {
        out.push_str(&format!(
            "  {} ({} frames)",
            format_duration(s.position_secs),
            s.position_frames
        ));
    }
    out.push('\n');

    if matches!(s.state, StudioTransportState::Paused) {
        let secs = s.paused_secs.unwrap_or(0);
        let by = s
            .paused_by
            .as_ref()
            .map(word)
            .unwrap_or_else(|| "unknown".into());
        out.push_str(&format!("  Paused: {secs}s (by {by})"));
        if let Some(note) = &s.auto_pause {
            out.push_str(&format!(" — {}: {}", note.reason, note.message));
        }
        out.push('\n');
    }

    if !s.sources.is_empty() {
        out.push_str(&format!("  Sources: {}\n", s.sources.join(", ")));
    }

    if !s.transmitters.is_empty() {
        let parts: Vec<String> = s
            .transmitters
            .iter()
            .map(|tx| {
                let mut desc = format!(
                    "{}: {}",
                    tx.id,
                    if tx.connected {
                        "connected"
                    } else {
                        "disconnected"
                    }
                );
                if let Some(pct) = tx.battery_pct {
                    desc.push_str(&format!(" {pct}%"));
                }
                if tx.muted == Some(true) {
                    desc.push_str(" muted");
                }
                desc
            })
            .collect();
        out.push_str(&format!("  Transmitters: {}\n", parts.join(", ")));
    }

    let mut lufs = Vec::new();
    if let Some(m) = s.lufs_m {
        lufs.push(format!("M {m:.1}"));
    }
    if let Some(st) = s.lufs_s {
        lufs.push(format!("S {st:.1}"));
    }
    if let Some(i) = s.lufs_i {
        lufs.push(format!("I {i:.1}"));
    }
    if !lufs.is_empty() {
        out.push_str(&format!("  Loudness: {} LUFS\n", lufs.join(" / ")));
    }

    if s.disk_free_bytes.is_some() || s.disk_left_secs.is_some() {
        let free = s
            .disk_free_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "unknown".into());
        let left = s
            .disk_left_secs
            .map(|sec| format!(" (~{} left)", format_duration(sec as f64)))
            .unwrap_or_default();
        out.push_str(&format!("  Disk: {free} free{left}\n"));
    }
    if let Some(lost) = sound_lost(s) {
        out.push_str(&format!("  {lost}\n"));
    }

    for p in &s.pending {
        out.push_str(&format!("  {}\n", format_pending_line(p)));
    }
    if let Some(t) = &s.last_trashed_take {
        out.push_str(&format!(
            "  Last trashed: '{}' ({}) -> {}\n",
            t.name,
            t.id,
            t.trash_path.display()
        ));
    }

    out
}

/// Formats a [`PendingConfirmation`] into one concise line.
pub fn format_pending_line(p: &PendingConfirmation) -> String {
    let state = word(&p.state);
    let base = format!("Pending {} ({state}): {}", p.id, p.summary);
    if p.state == PendingState::Pending {
        format!("{base}. Confirm in the Norse Voice window.")
    } else {
        base
    }
}

fn format_transport_change(verb: &str, status: &StudioStatus) -> String {
    let pos = format_duration(status.position_secs);
    let line = match &status.take_id {
        Some(id) => format!("Studio {verb} ({id}, {pos})."),
        None => format!("Studio {verb} ({pos})."),
    };
    match sound_lost(status) {
        Some(lost) => format!("{line}\n{lost}"),
        None => line,
    }
}

/// The warning about sound the open or last take lost, if it did.
fn sound_lost(status: &StudioStatus) -> Option<String> {
    let secs = status.sound_lost_secs?;
    Some(format!(
        "Warning: {:.1} s of sound was lost, because the disk or the computer could not keep up. \
         The take has silence there, with a marker.",
        secs.max(0.1)
    ))
}

/// Formats an [`ExportJobStatus`] for people.
pub fn format_export_job(job: &ExportJobStatus) -> String {
    match job.state {
        ExportJobState::Queued | ExportJobState::Running => {
            let stage = job
                .stage
                .as_ref()
                .map(|st| format!(", {} {:.0}%", word(st), job.fraction * 100.0))
                .unwrap_or_default();
            format!(
                "Export job {} ({}{stage}): {} -> {}\n",
                job.job_id,
                word(&job.state),
                job.take,
                job.target_dir.display()
            )
        }
        ExportJobState::Done => {
            let mut details = Vec::new();
            if let Some(preset) = &job.preset {
                details.push(format!("preset: {preset}"));
            }
            if !job.edited {
                details.push("raw".into());
            }
            let note = if details.is_empty() {
                String::new()
            } else {
                format!(" ({})", details.join(", "))
            };
            let mut out = format!(
                "Exported {} {} for '{}'{} to {}:\n",
                job.files.len(),
                if job.files.len() == 1 {
                    "file"
                } else {
                    "files"
                },
                job.take,
                note,
                job.target_dir.display()
            );
            for f in &job.files {
                out.push_str(&format!(
                    "  {} ({})",
                    f.path.display(),
                    format_bytes(f.bytes)
                ));
                if let Some(part) = &f.part_name {
                    out.push_str(&format!(" [part: {part}]"));
                }
                if let Some(l) = &f.loudness {
                    let sign = if l.change_db >= 0.0 { "+" } else { "" };
                    let status = if l.meets_target {
                        "meets target"
                    } else {
                        "off target"
                    };
                    let limited = if l.limited { ", limited" } else { "" };
                    out.push_str(&format!(
                        "\n    Loudness: measured {:.1} LUFS -> {:.1} LUFS (target {:.1} LUFS, {sign}{:.1} dB, peak {:.1}/{:.1} dBTP, {status}{limited})",
                        l.measured_lufs,
                        l.result_lufs,
                        l.target_lufs,
                        l.change_db,
                        l.result_true_peak_dbtp,
                        l.ceiling_dbtp,
                    ));
                }
                out.push('\n');
            }
            out
        }
        ExportJobState::Cancelled => {
            format!("Export job {} cancelled.\n", job.job_id)
        }
        ExportJobState::Failed => {
            let why = job.error.as_deref().unwrap_or("unknown error");
            format!("Export job {} failed: {why}\n", job.job_id)
        }
    }
}

/// Formats a Studio [`Event`] for `norse-voice-ctl watch`.
pub fn format_studio_event(event: &Event) -> Option<String> {
    let text = match event {
        Event::StudioTransportChanged { status } => {
            format!("Studio transport: {}", word(&status.state))
        }
        Event::StudioPendingChanged { pending } => {
            format!("Studio pending confirmations: {}", pending.len())
        }
        Event::StudioPendingResolved { pending } => {
            format!("Studio pending {}: {}", pending.id, word(&pending.state))
        }
        Event::StudioTakeAdded { take } => format!("Studio take added: {}", take.id),
        Event::StudioTakeChanged { take } => format!("Studio take changed: {}", take.id),
        Event::StudioNote { message } => format!("Studio note: {message}"),
        Event::StudioMarkerAdded { take, marker } => {
            format!(
                "Studio marker added to {take}: {} (frame {})",
                marker.id, marker.frame
            )
        }
        Event::StudioTakeEdited {
            take,
            version,
            step,
            ..
        } => {
            format!("Studio take edited: {take} v{version} ({})", step.label)
        }
        Event::StudioMixerChanged { .. } => "Studio mixer changed".into(),
        Event::StudioMixerParamChanged {
            channel,
            param,
            value,
            ..
        } => {
            format!("Studio mixer: {channel}.{param} = {value}")
        }
        Event::StudioPeaksGrew { take, frames } => {
            format!("Studio peaks grew: {take} ({frames} frames)")
        }
        Event::StudioVoicePresetsChanged => "Studio voice presets changed".into(),
        Event::StudioExportProgress {
            job_id,
            stage,
            fraction,
        } => {
            format!(
                "Studio export {job_id}: {} ({:.0}%)",
                word(stage),
                fraction * 100.0
            )
        }
        Event::StudioExportDone { job } => {
            format!("Studio export {}: {}", job.job_id, word(&job.state))
        }
        Event::StudioScriptLoaded { .. } => "Studio script loaded".into(),
        Event::StudioPrompterChanged { state } => format!(
            "Studio prompter: line {} (take {})",
            state.line_index + 1,
            state.current_take_no
        ),
        Event::MonitorStatus { status } => format!(
            "Monitor {}: {} ({})",
            status.device,
            if status.enabled { "on" } else { "off" },
            word(&status.mode)
        ),
        Event::PlaybackState { state } => format!(
            "Playback: {} (frame {}/{})",
            word(&state.state),
            state.frame,
            state.total_frames
        ),
        Event::LoopbackResult {
            device,
            state,
            result,
            error,
        } => match (state, result) {
            (LoopbackState::Completed, Some(res)) => format!(
                "Studio loopback {device}: {:.2} ms ({:.1} samples, SNR {:.1} dB, confidence {:.0}%)",
                res.latency_ms,
                res.latency_samples,
                res.snr_db,
                res.confidence * 100.0
            ),
            (LoopbackState::Failed, _) => format!(
                "Studio loopback {device}: failed{}",
                error
                    .as_deref()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            ),
            _ => format!("Studio loopback {device}: {}", word(state)),
        },
        _ => return None,
    };
    Some(text)
}

fn format_duration(secs: f64) -> String {
    let clamped = if secs.is_finite() && secs >= 0.0 {
        secs
    } else {
        0.0
    };
    let tenths = (clamped * 10.0).round() as u64;
    let total_secs = tenths / 10;
    let d = tenths % 10;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if hours > 0 {
        format!("{hours:02}:{mins:02}:{s:02}.{d}")
    } else {
        format!("{mins:02}:{s:02}.{d}")
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn run_hit(
    client: &mut Client,
    action: HitAction,
    take: String,
    hits: Vec<u32>,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    if action != HitAction::List {
        let places: Vec<u32> = hits.iter().map(|n| n - 1).collect();
        let (remove, restore) = match action {
            HitAction::Remove => (places, Vec::new()),
            HitAction::Restore => (Vec::new(), places),
            _ => (Vec::new(), Vec::new()),
        };
        // From the command line it is the person's own change (night decision 37).
        let req = Request::StudioSoundboardHitsEdit {
            take: take.clone(),
            remove,
            restore,
            undo: action == HitAction::Undo,
            wait: true,
            by: StudioCaller::User,
        };
        match client.call(&req)? {
            Response::StudioSoundboardHitsJob { note, .. } => {
                if !json {
                    writeln!(out, "{}", note.unwrap_or_default())?;
                }
            }
            other => return unexpected(other),
        }
    }
    match client.call(&Request::StudioListSoundboardHits { take })? {
        Response::StudioSoundboardHits {
            rate,
            hits,
            can_undo,
            ..
        } => {
            if json {
                return json_line(out, &hits);
            }
            if action != HitAction::List {
                return Ok(());
            }
            if hits.is_empty() {
                return writeln!(out, "No soundboard sounds were played into this take.");
            }
            let secs = |f: u64| f as f64 / f64::from(rate.max(1));
            for (i, h) in hits.iter().enumerate() {
                let name = if h.label.is_empty() { &h.pad } else { &h.label };
                let end = h
                    .to_frame
                    .map_or(String::new(), |t| format!(" to {:.2} s", secs(t)));
                let who = match h.by {
                    StudioCaller::Agent => "assistant",
                    StudioCaller::User => "you",
                };
                let removed = if h.removed {
                    "  [removed from mix]"
                } else {
                    ""
                };
                writeln!(
                    out,
                    "{:>3}  {:.2} s{end}  {name} ({who}){removed}",
                    i + 1,
                    secs(h.from_frame)
                )?;
            }
            if can_undo {
                writeln!(
                    out,
                    "'studio hit undo <take>' goes back to the mix before the last change."
                )?;
            }
            Ok(())
        }
        other => unexpected(other),
    }
}

fn unexpected<T>(r: Response) -> io::Result<T> {
    match r {
        Response::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::other(format!(
            "The service sent an answer this program does not expect ({other:?}). Update norse-voice-ctl and norse-voiced together."
        ))),
    }
}

fn json_line(out: &mut impl Write, v: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, v).map_err(io::Error::other)?;
    writeln!(out)
}

fn word(v: &impl Serialize) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

/// Frames per second of a chapter's times: its readings' length over their duration (the
/// chapter list carries no rate of its own).
fn ch_rate(ch: &nv_ipc::StudioChapter) -> f64 {
    ch.readings
        .iter()
        .find(|r| r.duration_secs > 0.0)
        .map_or(48_000.0, |r| {
            (r.to_frame - r.from_frame) as f64 / r.duration_secs
        })
}

/// `m:ss` (or `h:mm:ss`) for a time in seconds.
fn clock(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// "1 reading" or "2 readings, reading 2 heard".
fn readings_text(ch: &nv_ipc::StudioChapter) -> String {
    let n = ch.readings.len();
    if n <= 1 {
        return "1 reading".into();
    }
    match ch.readings.iter().rev().find(|r| r.in_use) {
        Some(r) => format!("{n} readings, reading {} heard", r.number),
        None => format!("{n} readings, none heard"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Command, parse_args};
    use nv_ipc::{
        AutoPauseConfig, AutoPauseNote, ExportFileOutcome, ExportLoudnessReport, ExportStage,
        PauseOrigin, PendingAction, PrompterMode, StudioTakeDetail, StudioTakeState,
        StudioTakeSummary, TransmitterState, VERSION, recv, send,
    };
    use std::io::{BufReader, BufWriter};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    struct TempSock {
        dir: PathBuf,
        sock: PathBuf,
    }

    impl TempSock {
        fn new() -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("nv-cli-test-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let sock = dir.join("daemon.sock");
            Self { dir, sock }
        }
    }

    impl Drop for TempSock {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn run_with_mock<F>(handler: F, f: impl FnOnce(&mut Client))
    where
        F: Fn(Request) -> Response + Send + 'static,
    {
        let temp = TempSock::new();
        let listener = UnixListener::bind(&temp.sock).unwrap();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = BufWriter::new(stream);
            while let Some(req) = recv::<Request>(&mut reader).unwrap() {
                let resp = match req {
                    Request::Hello { .. } => Response::Hello {
                        version: VERSION,
                        experimental: Default::default(),
                    },
                    other => handler(other),
                };
                send(&mut writer, &resp).unwrap();
            }
        });
        let mut client = Client::connect_to(&temp.sock, "cli-test").unwrap();
        f(&mut client);
        drop(client);
        handle.join().unwrap();
    }

    #[test]
    fn clean_gaps_lists_the_gaps_and_says_what_happened() {
        let finding = |id: &str, detail: &str| nv_ipc::StudioFinding {
            id: id.into(),
            from_frame: 0,
            to_frame: 0,
            strength_db: None,
            detail: detail.into(),
        };
        let mut result = nv_ipc::StudioAnalysisResult {
            take: "T1".into(),
            findings: vec![
                finding("g1", "Line 1 \u{2192} line 2: 2.10 s becomes 0.30 s"),
                finding("u1", "Speech runs across the line change; left as is."),
                finding(nv_ipc::LINE_GAPS_SUMMARY_ID, "1 gap, 1.8 s removed"),
            ],
            loudness: None,
            target_check: None,
            suggested_params: Vec::new(),
            applied: None,
        };
        let mut out = Vec::new();
        write_clean_gaps(&mut out, &result, true, false).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("g1   Line 1"), "{text}");
        assert!(text.contains("u1   Speech runs"), "{text}");
        assert!(text.contains("Preview: 1 gap, 1.8 s removed. Nothing was changed."));
        assert!(!text.contains("gaps-total"));

        result.applied = Some(StudioEditApplied {
            version: 2,
            step: 2,
            by: StudioCaller::User,
            label: "Clean gaps between lines".into(),
            edited_frames: 1,
        });
        let mut out = Vec::new();
        write_clean_gaps(&mut out, &result, false, false).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("as one step (undo with 'studio undo T1')"),
            "{text}"
        );
    }

    #[test]
    fn parses_the_chapter_commands_and_retake_only_asks() {
        assert_eq!(
            parse_args(s(&["studio", "chapters", "T1"]))
                .unwrap()
                .command,
            Command::Studio(StudioCommand::Chapters { take: "T1".into() })
        );
        assert_eq!(
            parse_args(s(&[
                "studio",
                "retake-chapter",
                "T1",
                "2",
                "--count-in",
                "3000"
            ]))
            .unwrap()
            .command,
            Command::Studio(StudioCommand::RetakeChapter {
                take: "T1".into(),
                chapter: 2,
                count_in_ms: Some(3000),
            })
        );
        assert_eq!(
            parse_args(s(&["studio", "use-reading", "T1", "2", "1"]))
                .unwrap()
                .command,
            Command::Studio(StudioCommand::UseReading {
                take: "T1".into(),
                chapter: 2,
                reading: 1,
            })
        );
        assert!(parse_args(s(&["studio", "retake-chapter", "T1", "0"])).is_err());
        assert_eq!(
            parse_args(s(&[
                "studio",
                "clean-gaps",
                "T1",
                "--pause",
                "700",
                "--preview"
            ]))
            .unwrap()
            .command,
            Command::Studio(StudioCommand::CleanGaps {
                take: "T1".into(),
                pause_ms: Some(700),
                preview: true,
            })
        );
        assert_eq!(
            parse_args(s(&["studio", "clean-gaps", "T1"]))
                .unwrap()
                .command,
            Command::Studio(StudioCommand::CleanGaps {
                take: "T1".into(),
                pause_ms: None,
                preview: false,
            })
        );
        assert!(parse_args(s(&["studio", "clean-gaps"])).is_err());
        assert!(parse_args(s(&["studio", "clean-gaps", "T1", "--pause", "100"])).is_err());
        assert!(parse_args(s(&["studio", "clean-gaps", "T1", "T2"])).is_err());
        assert!(parse_args(s(&["studio", "use-reading", "T1", "2"])).is_err());
        assert!(parse_args(s(&["studio", "chapters", "T1", "--count-in", "1"])).is_err());
        // The retake is only ever a request the person confirms in the app.
        run_with_mock(
            |req| match req {
                Request::StudioRequestRetakeChapter { take, chapter, .. } => {
                    assert_eq!((take.as_str(), chapter), ("T1", 2));
                    Response::StudioPending {
                        pending: PendingConfirmation {
                            id: "p1".into(),
                            action: nv_ipc::PendingAction::RetakeChapter {
                                take,
                                chapter,
                                count_in_secs: None,
                            },
                            requested_by: StudioCaller::User,
                            client: "cli".into(),
                            summary: "Read chapter 2 again".into(),
                            created_at: "2026-12-18T10:00:00".into(),
                            expires_in_secs: Some(60),
                            state: PendingState::Pending,
                        },
                    }
                }
                other => panic!("unexpected {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::RetakeChapter {
                        take: "T1".into(),
                        chapter: 2,
                        count_in_ms: None,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
            },
        );
    }

    #[test]
    fn parses_all_studio_subcommands_and_defaults() {
        assert_eq!(
            parse_args(s(&["studio", "status"])).unwrap().command,
            Command::Studio(StudioCommand::Status)
        );
        assert_eq!(
            parse_args(s(&["studio", "pause"])).unwrap().command,
            Command::Studio(StudioCommand::Pause)
        );
        assert_eq!(
            parse_args(s(&["studio", "stop"])).unwrap().command,
            Command::Studio(StudioCommand::Stop)
        );
        assert_eq!(
            parse_args(s(&["studio", "record"])).unwrap().command,
            Command::Studio(StudioCommand::Record {
                sources: vec![],
                title: None,
                count_in_ms: None,
            })
        );
        assert_eq!(
            parse_args(s(&["studio", "resume"])).unwrap().command,
            Command::Studio(StudioCommand::Resume {
                mode: ResumeMode::Here,
                preroll_secs: 0.0,
            })
        );
        assert_eq!(
            parse_args(s(&["studio", "marker"])).unwrap().command,
            Command::Studio(StudioCommand::Marker {
                label: None,
                at_ms: None,
                edited: false,
            })
        );
        assert_eq!(
            parse_args(s(&["studio", "retake"])).unwrap().command,
            Command::Studio(StudioCommand::Retake { line: None })
        );
        assert_eq!(
            parse_args(s(&["studio", "cut", "take-1", "1.5", "3.0"]))
                .unwrap()
                .command,
            Command::Studio(StudioCommand::Cut {
                take: "take-1".into(),
                from_secs: 1.5,
                to_secs: 3.0,
                why: None,
                edited: false,
            })
        );
        assert_eq!(
            parse_args(s(&["studio", "split-at", "take-1", "62.5"]))
                .unwrap()
                .command,
            Command::Studio(StudioCommand::SplitAt {
                take: "take-1".into(),
                at_secs: 62.5,
            })
        );
        assert!(
            parse_args(s(&["studio", "split-at", "take-1"]))
                .unwrap_err()
                .contains("missing arguments")
        );
        assert_eq!(
            build_split_request("t".into(), 1.0, 48_000).unwrap(),
            Request::StudioAddTakeMarkers {
                take: "t".into(),
                markers: vec![StudioNewMarker {
                    at_frame: 48_000,
                    label: "Split".into(),
                    kind: StudioMarkerKind::Split,
                }],
                label: Some(format!("Split at {}", format_duration(1.0))),
                by: StudioCaller::User,
            }
        );
        assert_eq!(
            parse_args(s(&["studio", "undo", "take-1"]))
                .unwrap()
                .command,
            Command::Studio(StudioCommand::Undo {
                take: "take-1".into(),
                by: None,
            })
        );
        assert_eq!(
            parse_args(s(&["studio", "history", "take-1"]))
                .unwrap()
                .command,
            Command::Studio(StudioCommand::History {
                take: "take-1".into(),
            })
        );
        assert_eq!(
            parse_args(s(&["studio", "export-presets"]))
                .unwrap()
                .command,
            Command::Studio(StudioCommand::ExportPresets)
        );
        assert_eq!(
            parse_args(s(&["studio", "export", "take-1", "/tmp/out"]))
                .unwrap()
                .command,
            Command::Studio(StudioCommand::Export {
                take: "take-1".into(),
                out: PathBuf::from("/tmp/out"),
                preset: None,
                what: ExportWhat::Mix,
                wait: false,
                raw: false,
                enhanced: false,
            })
        );
        assert_eq!(
            parse_args(s(&["studio", "cut", "--help"])).unwrap().command,
            Command::Studio(StudioCommand::Help)
        );
        assert_eq!(
            parse_args(s(&["studio", "undo", "-h"])).unwrap().command,
            Command::Studio(StudioCommand::Help)
        );
        assert_eq!(
            parse_args(s(&["studio", "history", "--help"]))
                .unwrap()
                .command,
            Command::Studio(StudioCommand::Help)
        );
        assert_eq!(
            parse_args(s(&["studio", "export-presets", "--help"]))
                .unwrap()
                .command,
            Command::Studio(StudioCommand::Help)
        );
        assert_eq!(
            parse_args(s(&["studio", "export", "--help"]))
                .unwrap()
                .command,
            Command::Studio(StudioCommand::Help)
        );
        assert_eq!(
            parse_args(s(&["studio"])).unwrap().command,
            Command::Studio(StudioCommand::Help)
        );
        assert_eq!(
            parse_args(s(&["studio", "help"])).unwrap().command,
            Command::Studio(StudioCommand::Help)
        );
        assert_eq!(
            parse_args(s(&["studio", "--help"])).unwrap().command,
            Command::Studio(StudioCommand::Help)
        );
    }

    #[test]
    fn parses_studio_flags_and_global_options_anywhere() {
        let cli = parse_args(s(&[
            "studio",
            "record",
            "--source",
            "sim-podmic-usb",
            "--source=pw:alsa_input.usb",
            "--title",
            "Episode --json",
            "--count-in",
            "2500",
            "--json",
            "--socket=/x/s.sock",
        ]))
        .unwrap();
        assert!(cli.json);
        assert_eq!(cli.socket, Some(PathBuf::from("/x/s.sock")));
        assert_eq!(
            cli.command,
            Command::Studio(StudioCommand::Record {
                sources: vec!["sim-podmic-usb".into(), "pw:alsa_input.usb".into()],
                title: Some("Episode --json".into()),
                count_in_ms: Some(2500),
            })
        );

        let cli = parse_args(s(&["--json", "studio", "resume", "--mode=pick-up"])).unwrap();
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Studio(StudioCommand::Resume {
                mode: ResumeMode::PickUp,
                preroll_secs: 0.0,
            })
        );

        let cli = parse_args(s(&["studio", "marker", "--label", "Flub", "--at-ms=4200"])).unwrap();
        assert_eq!(
            cli.command,
            Command::Studio(StudioCommand::Marker {
                label: Some("Flub".into()),
                at_ms: Some(4200),
                edited: false,
            })
        );

        let cli = parse_args(s(&["studio", "retake", "--line", "L-0001"])).unwrap();
        assert_eq!(
            cli.command,
            Command::Studio(StudioCommand::Retake {
                line: Some("L-0001".into()),
            })
        );

        let cli = parse_args(s(&[
            "studio",
            "cut",
            "--why",
            "retake",
            "take-1",
            "00:01.500",
            "01:02:03.250",
            "--json",
            "--socket=/x/cut.sock",
        ]))
        .unwrap();
        assert!(cli.json);
        assert_eq!(cli.socket, Some(PathBuf::from("/x/cut.sock")));
        assert_eq!(
            cli.command,
            Command::Studio(StudioCommand::Cut {
                take: "take-1".into(),
                from_secs: 1.5,
                to_secs: 3723.25,
                why: Some("retake".into()),
                edited: false,
            })
        );

        let cli = parse_args(s(&["--json", "studio", "undo", "take-1", "--agent"])).unwrap();
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Studio(StudioCommand::Undo {
                take: "take-1".into(),
                by: Some(StudioCaller::Agent),
            })
        );

        let cli = parse_args(s(&[
            "studio",
            "export",
            "--preset",
            "youtube-voice-wav",
            "take-1",
            "--what=parts",
            "/tmp/out/ep",
            "--wait",
            "--raw",
        ]))
        .unwrap();
        assert_eq!(
            cli.command,
            Command::Studio(StudioCommand::Export {
                take: "take-1".into(),
                out: PathBuf::from("/tmp/out/ep"),
                preset: Some("youtube-voice-wav".into()),
                what: ExportWhat::Parts,
                wait: true,
                raw: true,
                enhanced: false,
            })
        );

        // --enhanced asks for the edits with the Enhance version; not together with --raw.
        let cli = parse_args(s(&["studio", "export", "take-1", "/tmp/out", "--enhanced"])).unwrap();
        assert!(matches!(
            cli.command,
            Command::Studio(StudioCommand::Export {
                raw: false,
                enhanced: true,
                ..
            })
        ));
        let both = parse_args(s(&[
            "studio",
            "export",
            "take-1",
            "/tmp/out",
            "--raw",
            "--enhanced",
        ]))
        .unwrap_err();
        assert!(both.contains("not both"), "{both}");
    }

    #[test]
    fn rejects_invalid_studio_commands_and_flags() {
        assert!(
            parse_args(s(&["studio", "bogus"]))
                .unwrap_err()
                .contains("Unknown studio command")
        );
        assert!(
            parse_args(s(&["studio", "status", "extra"]))
                .unwrap_err()
                .contains("takes no arguments")
        );
        assert!(
            parse_args(s(&["studio", "pause", "--nope"]))
                .unwrap_err()
                .contains("Unknown option")
        );
        assert!(
            parse_args(s(&["studio", "record", "--count-in", "-10"]))
                .unwrap_err()
                .contains("valid millisecond")
        );
        assert!(
            parse_args(s(&["studio", "record", "--title"]))
                .unwrap_err()
                .contains("needs a take title")
        );
        assert!(
            parse_args(s(&["studio", "resume", "--mode", "fast"]))
                .unwrap_err()
                .contains("'here' or 'pick-up'")
        );
        assert!(
            parse_args(s(&["studio", "marker", "--at-ms", "abc"]))
                .unwrap_err()
                .contains("valid millisecond")
        );
        assert!(
            parse_args(s(&["studio", "retake", "extra"]))
                .unwrap_err()
                .contains("takes no positional arguments")
        );
        assert!(
            parse_args(s(&["studio", "export", "take-1"]))
                .unwrap_err()
                .contains("missing arguments")
        );
        assert!(
            parse_args(s(&["studio", "export", "take-1", "out", "extra"]))
                .unwrap_err()
                .contains("too many arguments")
        );
        assert!(
            parse_args(s(&["studio", "export", "take-1", "out", "--what", "stems"]))
                .unwrap_err()
                .contains("'mix', 'tracks', 'parts', or 'lines'")
        );
        assert!(
            parse_args(s(&["studio", "cut", "take-1", "1.0"]))
                .unwrap_err()
                .contains("missing arguments")
        );
        assert!(
            parse_args(s(&["studio", "cut", "take-1", "1.0", "2.0", "extra"]))
                .unwrap_err()
                .contains("too many arguments")
        );
        assert!(
            parse_args(s(&["studio", "cut", "take-1", "5.0", "2.0"]))
                .unwrap_err()
                .contains("after start time")
        );
        assert!(
            parse_args(s(&["studio", "cut", "take-1", "01:30", "01:30.0"]))
                .unwrap_err()
                .contains("after start time")
        );
        assert!(
            parse_args(s(&["studio", "cut", "take-1", "-1.0", "2.0"]))
                .unwrap_err()
                .contains("non-negative seconds")
        );
        assert!(
            parse_args(s(&["studio", "cut", "take-1", "1.0", "2.0", "--why"]))
                .unwrap_err()
                .contains("needs a reason")
        );
        assert!(
            parse_args(s(&["studio", "undo"]))
                .unwrap_err()
                .contains("missing arguments")
        );
        assert!(
            parse_args(s(&["studio", "undo", "take-1", "--nope"]))
                .unwrap_err()
                .contains("Unknown option")
        );
        assert!(
            parse_args(s(&["studio", "history"]))
                .unwrap_err()
                .contains("missing arguments")
        );
        assert!(
            parse_args(s(&["studio", "history", "take-1", "extra"]))
                .unwrap_err()
                .contains("too many arguments")
        );
        assert!(
            parse_args(s(&["studio", "export-presets", "extra"]))
                .unwrap_err()
                .contains("takes no arguments")
        );
    }

    #[test]
    fn builds_requests_correctly_and_never_bypasses_confirmation() {
        assert_eq!(
            build_record_request(
                vec!["sim-podmic-usb".into()],
                Some("Ep 1".into()),
                Some(1500)
            ),
            Request::StudioRequestStart {
                name: Some("Ep 1".into()),
                sources: vec!["sim-podmic-usb".into()],
                count_in_secs: Some(1.5),
            }
        );
        assert_eq!(
            build_pause_request(),
            Request::StudioPause {
                by: StudioCaller::User,
                reason: None,
            }
        );
        assert_eq!(
            build_resume_request(ResumeMode::PickUp, None, 0.0),
            Request::StudioRequestResume {
                mode: ResumeMode::PickUp,
                pick_up_from: None,
                preroll_secs: 0.0,
            }
        );
        assert_eq!(
            build_stop_request(),
            Request::StudioStop {
                by: StudioCaller::User,
            }
        );
        assert_eq!(
            build_record_marker_request(Some("Note".into())),
            Request::StudioRecordMarker {
                label: Some("Note".into()),
                kind: StudioMarkerKind::User,
                by: StudioCaller::User,
            }
        );
        assert_eq!(
            build_take_marker_request("take-1".into(), 2500, 48_000, Some("Cut".into())).unwrap(),
            Request::StudioAddTakeMarker {
                take: "take-1".into(),
                at_frame: 120_000,
                label: Some("Cut".into()),
                kind: StudioMarkerKind::User,
                by: StudioCaller::User,
            }
        );
        assert!(build_take_marker_request("take-1".into(), 1000, 0, None).is_err());
        assert_eq!(
            build_retake_request(),
            Request::StudioRetakeLine {
                by: StudioCaller::User,
            }
        );

        assert_eq!(
            build_cut_request("take-1".into(), 1.5, 3.25, 48_000, None).unwrap(),
            Request::StudioEditApply {
                take: "take-1".into(),
                ops: vec![StudioEditOp::Cut {
                    from: 72_000,
                    to: 156_000,
                    why: "you".into(),
                }],
                by: StudioCaller::User,
                label: "Cut 00:01.5-00:03.3".into(),
                expect_version: None,
            }
        );
        assert_eq!(
            build_cut_request("take-1".into(), 1.0, 2.0, 44_100, Some("retake".into())).unwrap(),
            Request::StudioEditApply {
                take: "take-1".into(),
                ops: vec![StudioEditOp::Cut {
                    from: 44_100,
                    to: 88_200,
                    why: "retake".into(),
                }],
                by: StudioCaller::User,
                label: "Cut 00:01.0-00:02.0".into(),
                expect_version: None,
            }
        );
        assert!(build_cut_request("take-1".into(), 1.0, 2.0, 0, None).is_err());
        assert!(build_cut_request("take-1".into(), 1.000_001, 1.000_002, 48_000, None).is_err());
        assert_eq!(
            build_undo_request("take-1".into(), None),
            Request::StudioEditUndo {
                take: "take-1".into(),
                by: None,
                expect_version: None,
            }
        );
        assert_eq!(
            build_undo_request("take-1".into(), Some(StudioCaller::Agent)),
            Request::StudioEditUndo {
                take: "take-1".into(),
                by: Some(StudioCaller::Agent),
                expect_version: None,
            }
        );
        assert_eq!(
            build_history_request("take-1".into()),
            Request::StudioEditHistory {
                take: "take-1".into(),
            }
        );

        // Directory vs file export target resolution
        assert_eq!(
            build_export_request(
                "take-1".into(),
                Path::new("/tmp/exports"),
                Some("youtube-voice".into()),
                ExportWhat::Parts,
                true,
            ),
            Request::StudioExportStart {
                take: "take-1".into(),
                preset: Some("youtube-voice".into()),
                format: None,
                what: ExportWhat::Parts,
                target_dir: Some(PathBuf::from("/tmp/exports")),
                edited: true,
                by: StudioCaller::User,
                base_name: None,
                conflict: None,
                tracks: None,
                range: None,
                split_at_pauses: false,
                loudness_override: None,
                chapter_timestamps: false,
                enhanced: false,
            }
        );
        assert_eq!(
            build_export_request(
                "take-1".into(),
                Path::new("episode.wav"),
                None,
                ExportWhat::Mix,
                true,
            ),
            Request::StudioExportStart {
                take: "take-1".into(),
                preset: None,
                format: Some(ExportFormatSpec::Wav { bits: 24 }),
                what: ExportWhat::Mix,
                target_dir: Some(PathBuf::from(".")),
                edited: true,
                by: StudioCaller::User,
                base_name: Some("episode".into()),
                conflict: None,
                tracks: None,
                range: None,
                split_at_pauses: false,
                loudness_override: None,
                chapter_timestamps: false,
                enhanced: false,
            }
        );
        assert_eq!(
            build_export_request(
                "take-1".into(),
                Path::new("/tmp/out/episode.mp3"),
                Some("podcast-mp3".into()),
                ExportWhat::Mix,
                false,
            ),
            Request::StudioExportStart {
                take: "take-1".into(),
                preset: Some("podcast-mp3".into()),
                format: None,
                what: ExportWhat::Mix,
                target_dir: Some(PathBuf::from("/tmp/out")),
                edited: false,
                by: StudioCaller::User,
                base_name: Some("episode".into()),
                conflict: None,
                tracks: None,
                range: None,
                split_at_pauses: false,
                loudness_override: None,
                chapter_timestamps: false,
                enhanced: false,
            }
        );
    }

    #[test]
    fn formats_status_pending_and_export_human_and_json() {
        let status = StudioStatus {
            state: StudioTransportState::Paused,
            take_id: Some("2026-12-13-100000".into()),
            take_name: Some("Morning Intro".into()),
            take_dir: None,
            rate: 48_000,
            position_frames: 480_000,
            position_secs: 10.0,
            paused_secs: Some(4),
            paused_by: Some(PauseOrigin::Auto),
            stopped_by: None,
            count_in_left_secs: None,
            auto_pause: Some(AutoPauseNote {
                reason: "transmitter_dropout".into(),
                message: "TX1 disconnected".into(),
            }),
            pause_count: 1,
            disk_free_bytes: Some(2 * 1024 * 1024 * 1024),
            disk_left_secs: Some(3600),
            sound_lost_secs: None,
            sources: vec!["sim-wireless-micro".into()],
            transmitters: vec![TransmitterState {
                id: "tx1".into(),
                connected: false,
                battery_pct: Some(72),
                muted: Some(true),
            }],
            lufs_m: Some(-16.2),
            lufs_s: Some(-16.5),
            lufs_i: Some(-16.8),
            auto_pause_config: AutoPauseConfig::default(),
            allow_agent_mixer_during_recording: false,
            pending: vec![PendingConfirmation {
                id: "p-1".into(),
                action: PendingAction::ResumeRecording {
                    mode: ResumeMode::Here,
                    pick_up_from: None,
                    preroll_secs: 0.0,
                },
                requested_by: StudioCaller::User,
                client: "cli".into(),
                summary: "Resume recording".into(),
                created_at: "2026-12-13T10:00:10".into(),
                expires_in_secs: Some(60),
                state: PendingState::Pending,
            }],
            last_trashed_take: None,
        };

        let text = format_studio_status(&status);
        assert!(text.contains("Studio: paused"), "{text}");
        assert!(text.contains("Morning Intro"), "{text}");
        assert!(text.contains("Paused: 4s (by auto)"), "{text}");
        assert!(text.contains("TX1 disconnected"), "{text}");
        assert!(text.contains("tx1: disconnected 72% muted"), "{text}");
        assert!(text.contains("I -16.8 LUFS"), "{text}");
        assert!(text.contains("Pending p-1 (pending)"), "{text}");
        assert!(!text.contains("lost"), "{text}");

        let lossy = StudioStatus {
            sound_lost_secs: Some(1.25),
            ..status
        };
        let text = format_studio_status(&lossy);
        assert!(text.contains("Warning: 1.2 s of sound was lost"), "{text}");
        let stopped = format_transport_change("Stopped", &lossy);
        assert!(stopped.starts_with("Studio Stopped"), "{stopped}");
        assert!(stopped.contains("1.2 s of sound was lost"), "{stopped}");

        let job = ExportJobStatus {
            job_id: "job-7".into(),
            take: "take-1".into(),
            preset: Some("youtube-voice".into()),
            format: None,
            what: ExportWhat::Mix,
            target_dir: PathBuf::from("/tmp/out"),
            edited: true,
            state: ExportJobState::Done,
            stage: Some(ExportStage::Finishing),
            fraction: 1.0,
            files_planned: Vec::new(),
            files: vec![ExportFileOutcome {
                path: PathBuf::from("/tmp/out/take-1.wav"),
                part_name: None,
                bytes: 2_097_152,
                sample_rate: 48_000,
                channels: 2,
                frames: 48_000,
                loudness: None,
            }],
            chapter_timestamps_file: None,
            error: None,
        };
        let export_text = format_export_job(&job);
        assert!(
            export_text.contains("Exported 1 file for 'take-1'"),
            "{export_text}"
        );
        assert!(export_text.contains("2.0 MiB"), "{export_text}");
    }

    #[test]
    fn mock_daemon_drives_studio_commands_including_wait_and_confirmations() {
        // 1. studio record -> StudioRequestStart -> StudioPending
        run_with_mock(
            |req| match req {
                Request::StudioRequestStart {
                    name,
                    sources,
                    count_in_secs,
                } => {
                    assert_eq!(name.as_deref(), Some("Ep 2"));
                    assert_eq!(sources, vec!["sim-podmic-usb".to_string()]);
                    assert_eq!(count_in_secs, Some(2.0));
                    Response::StudioPending {
                        pending: PendingConfirmation {
                            id: "pend-1".into(),
                            action: PendingAction::StartRecording {
                                name,
                                sources,
                                count_in_secs,
                            },
                            requested_by: StudioCaller::User,
                            client: "cli".into(),
                            summary: "Start recording Ep 2".into(),
                            created_at: "2026-12-13T10:00:00".into(),
                            expires_in_secs: Some(60),
                            state: PendingState::Pending,
                        },
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Record {
                        sources: vec!["sim-podmic-usb".into()],
                        title: Some("Ep 2".into()),
                        count_in_ms: Some(2000),
                    },
                    client,
                    true,
                    &mut out,
                )
                .unwrap();
                let line = String::from_utf8(out).unwrap();
                let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                assert_eq!(val["id"], "pend-1");
                assert_eq!(val["state"], "pending");
            },
        );

        // 2. studio marker --at-ms resolves take via StudioStatus and sends StudioAddTakeMarker
        run_with_mock(
            |req| match req {
                Request::StudioStatus => Response::StudioStatus {
                    status: StudioStatus {
                        state: StudioTransportState::Recording,
                        take_id: Some("take-42".into()),
                        rate: 48_000,
                        ..StudioStatus::default()
                    },
                },
                Request::StudioAddTakeMarker {
                    take,
                    at_frame,
                    label,
                    ..
                } => {
                    assert_eq!(take, "take-42");
                    assert_eq!(at_frame, 72_000);
                    Response::StudioMarkerAdded {
                        marker: StudioMarker {
                            id: "m-1".into(),
                            frame: at_frame,
                            kind: StudioMarkerKind::User,
                            label: label.unwrap_or_default(),
                            by: Some(StudioCaller::User),
                        },
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Marker {
                        label: Some("Here".into()),
                        at_ms: Some(1500),
                        edited: false,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(s.contains("Marker m-1 'Here' added at frame 72000."), "{s}");
            },
        );

        // 3. studio retake --line checks active line before calling StudioRetakeLine
        run_with_mock(
            |req| match req {
                Request::StudioPrompterStatus => Response::StudioPrompter {
                    state: PrompterState {
                        loaded: true,
                        mode: PrompterMode::Manual,
                        wpm: 150,
                        learned_wpm: None,
                        line_index: 1,
                        line_id: Some("L-0002".into()),
                        word_index: 0,
                        current_take_no: 1,
                        waiting_for_manual_pause: false,
                        voice_active: false,
                        follow_state: nv_ipc::FollowState::VoiceOnly,
                        follow_on_cpu: false,
                        visible: true,
                        missing_only: false,
                        retake_chapter: None,
                    },
                },
                Request::StudioRetakeLine { by } => {
                    assert_eq!(by, StudioCaller::User);
                    Response::StudioPrompter {
                        state: PrompterState {
                            loaded: true,
                            mode: PrompterMode::Manual,
                            wpm: 150,
                            learned_wpm: None,
                            line_index: 1,
                            line_id: Some("L-0002".into()),
                            word_index: 0,
                            current_take_no: 2,
                            waiting_for_manual_pause: false,
                            voice_active: false,
                            follow_state: nv_ipc::FollowState::VoiceOnly,
                            follow_on_cpu: false,
                            visible: true,
                            missing_only: false,
                            retake_chapter: None,
                        },
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Retake {
                        line: Some("L-0002".into()),
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let text = String::from_utf8(out).unwrap();
                assert!(
                    text.contains("Retake marked on line L-0002 (take 2)."),
                    "{text}"
                );

                let mut out_err = Vec::new();
                let err = run_studio(
                    StudioCommand::Retake {
                        line: Some("L-9999".into()),
                    },
                    client,
                    false,
                    &mut out_err,
                )
                .unwrap_err();
                assert!(err.to_string().contains("not the active teleprompter line"));
            },
        );

        // 4. studio export --wait polls StudioExportStatus until Done
        let polls = std::sync::Arc::new(AtomicU32::new(0));
        let polls_srv = polls.clone();
        run_with_mock(
            move |req| match req {
                Request::StudioExportStart {
                    take,
                    preset,
                    what,
                    target_dir,
                    ..
                } => {
                    assert_eq!(take, "take-1");
                    assert_eq!(preset.as_deref(), Some("youtube-voice"));
                    assert_eq!(what, ExportWhat::Mix);
                    assert_eq!(target_dir, Some(PathBuf::from("/tmp/exp")));
                    Response::StudioExportJob {
                        job: ExportJobStatus {
                            job_id: "job-1".into(),
                            take,
                            preset,
                            format: None,
                            what,
                            target_dir: PathBuf::from("/tmp/exp"),
                            edited: true,
                            state: ExportJobState::Running,
                            stage: Some(ExportStage::Normalising),
                            fraction: 0.4,
                            files_planned: vec![],
                            files: vec![],
                            chapter_timestamps_file: None,
                            error: None,
                        },
                    }
                }
                Request::StudioExportStatus { job_id } => {
                    assert_eq!(job_id, "job-1");
                    let n = polls_srv.fetch_add(1, Ordering::Relaxed);
                    let done = n >= 1;
                    Response::StudioExportJob {
                        job: ExportJobStatus {
                            job_id,
                            take: "take-1".into(),
                            preset: Some("youtube-voice".into()),
                            format: None,
                            what: ExportWhat::Mix,
                            target_dir: PathBuf::from("/tmp/exp"),
                            edited: true,
                            state: if done {
                                ExportJobState::Done
                            } else {
                                ExportJobState::Running
                            },
                            stage: Some(ExportStage::Finishing),
                            fraction: if done { 1.0 } else { 0.8 },
                            files_planned: vec![PathBuf::from("/tmp/exp/take-1.wav")],
                            files: if done {
                                vec![ExportFileOutcome {
                                    path: PathBuf::from("/tmp/exp/take-1.wav"),
                                    part_name: None,
                                    bytes: 4096,
                                    sample_rate: 48_000,
                                    channels: 1,
                                    frames: 1000,
                                    loudness: None,
                                }]
                            } else {
                                vec![]
                            },
                            chapter_timestamps_file: None,
                            error: None,
                        },
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Export {
                        take: "take-1".into(),
                        out: PathBuf::from("/tmp/exp"),
                        preset: Some("youtube-voice".into()),
                        what: ExportWhat::Mix,
                        wait: true,
                        raw: false,
                        enhanced: false,
                    },
                    client,
                    true,
                    &mut out,
                )
                .unwrap();
                assert_eq!(polls.load(Ordering::Relaxed), 2);
                let line = String::from_utf8(out).unwrap();
                let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                assert_eq!(val["state"], "done");
                assert_eq!(val["files"][0]["bytes"], 4096);
            },
        );

        // 5. studio export --wait returns Err when job fails
        run_with_mock(
            |req| match req {
                Request::StudioExportStart { .. } => Response::StudioExportJob {
                    job: ExportJobStatus {
                        job_id: "job-bad".into(),
                        take: "take-1".into(),
                        preset: None,
                        format: None,
                        what: ExportWhat::Mix,
                        target_dir: PathBuf::from("/tmp/bad"),
                        edited: true,
                        state: ExportJobState::Failed,
                        stage: None,
                        fraction: 0.0,
                        files_planned: vec![],
                        files: vec![],
                        chapter_timestamps_file: None,
                        error: Some("folder does not exist".into()),
                    },
                },
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                let err = run_studio(
                    StudioCommand::Export {
                        take: "take-1".into(),
                        out: PathBuf::from("/tmp/bad"),
                        preset: None,
                        what: ExportWhat::Mix,
                        wait: true,
                        raw: false,
                        enhanced: false,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap_err();
                assert!(err.to_string().contains("folder does not exist"));
            },
        );

        // 6. studio marker --at-ms falls back to StudioGetTake if StudioStatus.rate == 0
        run_with_mock(
            |req| match req {
                Request::StudioStatus => Response::StudioStatus {
                    status: StudioStatus {
                        state: StudioTransportState::Stopped,
                        take_id: Some("take-stopped".into()),
                        rate: 0,
                        ..StudioStatus::default()
                    },
                },
                Request::StudioGetTake { take } => Response::StudioTake {
                    take: StudioTakeDetail {
                        summary: StudioTakeSummary {
                            id: take,
                            name: "Stopped".into(),
                            path: PathBuf::from("/tmp/t"),
                            started_iso: "2026-12-13T09:00:00".into(),
                            stopped_iso: Some("2026-12-13T09:01:00".into()),
                            rate: 48_000,
                            frames: 48_000,
                            duration_secs: 1.0,
                            edited_frames: 48_000,
                            edited_duration_secs: 1.0,
                            channels: 1,
                            tracks: vec![],
                            state: StudioTakeState::Complete,
                            size_bytes: 0,
                            marker_count: 0,
                            pause_count: 0,
                            has_edits: false,
                            edits_version: None,
                        },
                        markers: vec![],
                        pauses: vec![],
                        edits: Default::default(),
                        script_parts: Vec::new(),
                        line_takes: vec![],
                        room_tone: None,
                        early_speech: None,
                    },
                },
                Request::StudioAddTakeMarker { take, at_frame, .. } => {
                    assert_eq!(take, "take-stopped");
                    assert_eq!(at_frame, 24_000);
                    Response::StudioMarkerAdded {
                        marker: StudioMarker {
                            id: "m-2".into(),
                            frame: at_frame,
                            kind: StudioMarkerKind::User,
                            label: String::new(),
                            by: Some(StudioCaller::User),
                        },
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Marker {
                        label: None,
                        at_ms: Some(500),
                        edited: false,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(s.contains("Marker m-2 added at frame 24000."), "{s}");
            },
        );

        // 7. status, pause, resume (StudioRequestResume), stop, marker (no --at-ms), retake (no --line)
        run_with_mock(
            |req| match req {
                Request::StudioStatus => Response::StudioStatus {
                    status: StudioStatus {
                        state: StudioTransportState::Recording,
                        take_id: Some("t-1".into()),
                        position_frames: 48_000,
                        position_secs: 1.0,
                        ..StudioStatus::default()
                    },
                },
                Request::StudioPause { by, .. } => {
                    assert_eq!(by, StudioCaller::User);
                    Response::StudioTransport {
                        status: StudioStatus {
                            state: StudioTransportState::Paused,
                            take_id: Some("t-1".into()),
                            position_secs: 1.0,
                            ..StudioStatus::default()
                        },
                    }
                }
                Request::StudioRequestResume { mode, .. } => {
                    assert_eq!(mode, ResumeMode::Here);
                    Response::StudioPending {
                        pending: PendingConfirmation {
                            id: "p-res".into(),
                            action: PendingAction::ResumeRecording {
                                mode,
                                pick_up_from: None,
                                preroll_secs: 0.0,
                            },
                            requested_by: StudioCaller::User,
                            client: "cli".into(),
                            summary: "Resume recording".into(),
                            created_at: "2026-12-13T10:01:00".into(),
                            expires_in_secs: Some(60),
                            state: PendingState::Pending,
                        },
                    }
                }
                Request::StudioStop { by } => {
                    assert_eq!(by, StudioCaller::User);
                    Response::StudioTransport {
                        status: StudioStatus {
                            state: StudioTransportState::Stopped,
                            take_id: Some("t-1".into()),
                            position_secs: 2.0,
                            ..StudioStatus::default()
                        },
                    }
                }
                Request::StudioRecordMarker { label, kind, by } => {
                    assert_eq!(label.as_deref(), Some("Good"));
                    assert_eq!(kind, StudioMarkerKind::User);
                    assert_eq!(by, StudioCaller::User);
                    Response::StudioMarkerAdded {
                        marker: StudioMarker {
                            id: "m-9".into(),
                            frame: 48_000,
                            kind,
                            label: label.unwrap_or_default(),
                            by: Some(by),
                        },
                    }
                }
                Request::StudioRetakeLine { by } => {
                    assert_eq!(by, StudioCaller::User);
                    Response::StudioPrompter {
                        state: PrompterState {
                            loaded: true,
                            line_index: 0,
                            line_id: Some("L-1".into()),
                            current_take_no: 2,
                            ..PrompterState::default()
                        },
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(StudioCommand::Status, client, false, &mut out).unwrap();
                assert!(
                    String::from_utf8(out)
                        .unwrap()
                        .contains("Studio: recording")
                );

                let mut out = Vec::new();
                run_studio(StudioCommand::Pause, client, false, &mut out).unwrap();
                assert!(String::from_utf8(out).unwrap().contains("Studio Paused"));

                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Resume {
                        mode: ResumeMode::Here,
                        preroll_secs: 0.0,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                assert!(
                    String::from_utf8(out)
                        .unwrap()
                        .contains("Pending p-res (pending)")
                );

                let mut out = Vec::new();
                run_studio(StudioCommand::Stop, client, false, &mut out).unwrap();
                assert!(String::from_utf8(out).unwrap().contains("Studio Stopped"));

                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Marker {
                        label: Some("Good".into()),
                        at_ms: None,
                        edited: false,
                    },
                    client,
                    true,
                    &mut out,
                )
                .unwrap();
                let v: serde_json::Value =
                    serde_json::from_str(String::from_utf8(out).unwrap().trim()).unwrap();
                assert_eq!(v["id"], "m-9");

                let mut out = Vec::new();
                run_studio(StudioCommand::Retake { line: None }, client, true, &mut out).unwrap();
                let v: serde_json::Value =
                    serde_json::from_str(String::from_utf8(out).unwrap().trim()).unwrap();
                assert_eq!(v["current_take_no"], 2);
            },
        );
    }

    #[test]
    fn formats_studio_watch_events() {
        let ev = Event::StudioExportProgress {
            job_id: "j1".into(),
            stage: ExportStage::Encoding,
            fraction: 0.75,
        };
        assert_eq!(
            format_studio_event(&ev).as_deref(),
            Some("Studio export j1: encoding (75%)")
        );
        assert!(format_studio_event(&Event::ProfilesChanged).is_none());
    }

    #[test]
    fn parses_timestamps_and_converts_to_frames() {
        assert_eq!(parse_time_secs("0", "<from>").unwrap(), 0.0);
        assert_eq!(parse_time_secs(" 1.5 ", "<from>").unwrap(), 1.5);
        assert_eq!(parse_time_secs("12.345", "<from>").unwrap(), 12.345);
        assert_eq!(parse_time_secs("01:30", "<from>").unwrap(), 90.0);
        assert_eq!(parse_time_secs("01:30.250", "<from>").unwrap(), 90.25);
        assert_eq!(parse_time_secs("90:00.5", "<from>").unwrap(), 5400.5);
        assert_eq!(parse_time_secs("01:02:03.250", "<from>").unwrap(), 3723.25);
        assert_eq!(parse_time_secs("00:00:00", "<from>").unwrap(), 0.0);

        assert_eq!(secs_to_frame(1.5, 48_000).unwrap(), 72_000);
        assert_eq!(secs_to_frame(0.001, 48_000).unwrap(), 48);
        assert_eq!(secs_to_frame(0.001, 44_100).unwrap(), 44);
        assert_eq!(secs_to_frame(3723.25, 48_000).unwrap(), 178_716_000);

        for bad in [
            "", "   ", "-1", "-0.0", "+1.5", "NaN", "inf", "1.5s", ":30", "1:", "1:2:3:4", "01:60",
            "01:60.0", "01:70:00", "01:-10", "01: 30", "01:+10",
        ] {
            assert!(
                parse_time_secs(bad, "<from>").is_err(),
                "expected '{bad}' to be rejected"
            );
        }
        assert!(secs_to_frame(1.0, 0).is_err());
        assert!(secs_to_frame(-0.5, 48_000).is_err());
        assert!(secs_to_frame(f64::NAN, 48_000).is_err());
    }

    #[test]
    fn formats_edit_history_presets_and_loudness_report() {
        let steps = vec![
            StudioEditStep {
                id: 1,
                by: StudioCaller::User,
                label: "Cut 00:01.0-00:02.5".into(),
                tool: None,
                time: "2026-12-13T10:05:00".into(),
                change_count: 1,
                reverted: false,
            },
            StudioEditStep {
                id: 2,
                by: StudioCaller::Agent,
                label: "Remove silences".into(),
                tool: None,
                time: "2026-12-13T10:06:10".into(),
                change_count: 3,
                reverted: false,
            },
        ];
        let state = StudioEditState {
            version: 3,
            edited_frames: 120_000,
            ..StudioEditState::default()
        };
        let hist = format_edit_history("take-1", 3, 1, &steps, &state);
        assert!(hist.contains("1 applied, 1 undone"), "{hist}");
        assert!(
            hist.contains("#1   [applied]  2026-12-13T10:05:00  you        Cut 00:01.0-00:02.5"),
            "{hist}"
        );
        assert!(
            hist.contains("#2   [undone]   2026-12-13T10:06:10  assistant  Remove silences"),
            "{hist}"
        );

        let empty_hist = format_edit_history("take-1", 0, 0, &[], &StudioEditState::default());
        assert!(empty_hist.contains("(no edit steps)"), "{empty_hist}");

        let presets = vec![
            ExportPresetSummary {
                id: "youtube-voice-wav".into(),
                name: "YouTube voice: WAV 24-bit mono (-16 LUFS)".into(),
                format: "WAV".into(),
                extension: "wav".into(),
                lossy: false,
                needs_ffmpeg: false,
                available: true,
                per_track: false,
                target_lufs_stereo: Some(-16.0),
                target_lufs_mono: Some(-16.0),
                ceiling_dbtp: Some(-1.0),
                settings_summary: vec![],
            },
            ExportPresetSummary {
                id: "apple-aac-128".into(),
                name: "Apple: AAC 128 kbps".into(),
                format: "AAC in M4A".into(),
                extension: "m4a".into(),
                lossy: true,
                needs_ffmpeg: true,
                available: false,
                per_track: false,
                target_lufs_stereo: Some(-16.0),
                target_lufs_mono: Some(-19.0),
                ceiling_dbtp: Some(-1.0),
                settings_summary: vec![],
            },
        ];
        let presets_text = format_export_presets(&presets);
        assert!(presets_text.contains("youtube-voice-wav"), "{presets_text}");
        assert!(presets_text.contains("-16.0 LUFS"), "{presets_text}");
        assert!(
            presets_text.contains("stereo -16.0 / mono -19.0 LUFS"),
            "{presets_text}"
        );
        assert!(
            presets_text.contains("unavailable (needs ffmpeg)"),
            "{presets_text}"
        );

        let job = ExportJobStatus {
            job_id: "job-loud".into(),
            take: "take-1".into(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what: ExportWhat::Parts,
            target_dir: PathBuf::from("/tmp/out"),
            edited: false,
            state: ExportJobState::Done,
            stage: Some(ExportStage::Finishing),
            fraction: 1.0,
            files_planned: Vec::new(),
            files: vec![ExportFileOutcome {
                path: PathBuf::from("/tmp/out/01_intro.wav"),
                part_name: Some("Intro".into()),
                bytes: 1_048_576,
                sample_rate: 48_000,
                channels: 1,
                frames: 48_000,
                loudness: Some(ExportLoudnessReport {
                    measured_lufs: -21.4,
                    measured_true_peak_dbtp: -6.2,
                    target_lufs: -16.0,
                    ceiling_dbtp: -1.0,
                    change_db: 5.4,
                    limited: true,
                    result_lufs: -16.0,
                    result_true_peak_dbtp: -1.0,
                    meets_target: true,
                }),
            }],
            chapter_timestamps_file: None,
            error: None,
        };
        let export_text = format_export_job(&job);
        assert!(
            export_text.contains("preset: youtube-voice-wav, raw"),
            "{export_text}"
        );
        assert!(export_text.contains("[part: Intro]"), "{export_text}");
        assert!(
            export_text.contains(
                "measured -21.4 LUFS -> -16.0 LUFS (target -16.0 LUFS, +5.4 dB, peak -1.0/-1.0 dBTP, meets target, limited)"
            ),
            "{export_text}"
        );
    }

    #[test]
    fn mock_daemon_drives_cut_undo_history_and_preset_export() {
        fn take_detail(id: String, rate: u32) -> StudioTakeDetail {
            StudioTakeDetail {
                summary: StudioTakeSummary {
                    id,
                    name: "Episode 1".into(),
                    path: PathBuf::from("/tmp/take-1"),
                    started_iso: "2026-12-13T09:00:00".into(),
                    stopped_iso: Some("2026-12-13T09:02:00".into()),
                    rate,
                    frames: 480_000,
                    duration_secs: 10.0,
                    edited_frames: 480_000,
                    edited_duration_secs: 10.0,
                    channels: 1,
                    tracks: vec![],
                    state: StudioTakeState::Complete,
                    size_bytes: 0,
                    marker_count: 0,
                    pause_count: 0,
                    has_edits: false,
                    edits_version: None,
                },
                markers: vec![],
                pauses: vec![],
                edits: Default::default(),
                script_parts: Vec::new(),
                line_takes: vec![],
                room_tone: None,
                early_speech: None,
            }
        }

        // 1. studio cut resolves take rate via StudioGetTake and applies StudioEditOp::Cut
        run_with_mock(
            |req| match req {
                Request::StudioGetTake { take } => Response::StudioTake {
                    take: take_detail(take, 48_000),
                },
                Request::StudioEditApply {
                    take,
                    ops,
                    by,
                    label,
                    expect_version,
                } => {
                    assert_eq!(take, "take-1");
                    assert_eq!(by, StudioCaller::User);
                    assert_eq!(expect_version, None);
                    assert_eq!(label, "Cut 00:01.5-00:03.0");
                    assert_eq!(
                        ops,
                        vec![StudioEditOp::Cut {
                            from: 72_000,
                            to: 144_000,
                            why: "flub".into(),
                        }]
                    );
                    Response::StudioEditApplied {
                        take,
                        applied: StudioEditApplied {
                            version: 1,
                            step: 1,
                            by: StudioCaller::User,
                            label,
                            edited_frames: 408_000,
                        },
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Cut {
                        take: "take-1".into(),
                        from_secs: 1.5,
                        to_secs: 3.0,
                        why: Some("flub".into()),
                        edited: false,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(s.contains("Cut on 'take-1': Cut 00:01.5-00:03.0"), "{s}");
                assert!(s.contains("step #1, by you, v1"), "{s}");
                assert!(s.contains("00:08.5 (408000 frames)"), "{s}");

                let mut out_json = Vec::new();
                run_studio(
                    StudioCommand::Cut {
                        take: "take-1".into(),
                        from_secs: 1.5,
                        to_secs: 3.0,
                        why: Some("flub".into()),
                        edited: false,
                    },
                    client,
                    true,
                    &mut out_json,
                )
                .unwrap();
                let v: serde_json::Value =
                    serde_json::from_str(String::from_utf8(out_json).unwrap().trim()).unwrap();
                assert_eq!(v["take"], "take-1");
                assert_eq!(v["step"], 1);
                assert_eq!(v["version"], 1);
                assert_eq!(v["by"], "you");
                assert_eq!(v["edited_frames"], 408_000);
            },
        );

        // 2. studio cut fails cleanly when take has rate == 0
        run_with_mock(
            |req| match req {
                Request::StudioGetTake { take } => Response::StudioTake {
                    take: take_detail(take, 0),
                },
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                let err = run_studio(
                    StudioCommand::Cut {
                        take: "take-0".into(),
                        from_secs: 1.0,
                        to_secs: 2.0,
                        why: None,
                        edited: false,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap_err();
                assert!(err.to_string().contains("no sample rate"), "{err}");
            },
        );

        // 3. studio undo (default by: None and --agent) and studio history
        run_with_mock(
            |req| match req {
                Request::StudioEditUndo {
                    take,
                    by,
                    expect_version,
                } => {
                    assert_eq!(take, "take-1");
                    assert_eq!(expect_version, None);
                    Response::StudioEditApplied {
                        take,
                        applied: StudioEditApplied {
                            version: 4,
                            step: 2,
                            by: by.unwrap_or(StudioCaller::User),
                            label: "Remove silences".into(),
                            edited_frames: 480_000,
                        },
                    }
                }
                Request::StudioEditHistory { take } => {
                    assert_eq!(take, "take-1");
                    Response::StudioEditHistory {
                        take,
                        version: 4,
                        cursor: 1,
                        steps: vec![
                            StudioEditStep {
                                id: 1,
                                by: StudioCaller::User,
                                label: "Cut 00:01.0-00:02.0".into(),
                                tool: None,
                                time: "2026-12-13T10:00:00".into(),
                                change_count: 1,
                                reverted: false,
                            },
                            StudioEditStep {
                                id: 2,
                                by: StudioCaller::Agent,
                                label: "Remove silences".into(),
                                tool: None,
                                time: "2026-12-13T10:01:00".into(),
                                change_count: 2,
                                reverted: false,
                            },
                        ],
                        state: StudioEditState {
                            version: 4,
                            edited_frames: 432_000,
                            ..StudioEditState::default()
                        },
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Undo {
                        take: "take-1".into(),
                        by: None,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(s.contains("Undid on 'take-1': Remove silences"), "{s}");
                assert!(s.contains("step #2, by you, v4"), "{s}");

                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Undo {
                        take: "take-1".into(),
                        by: Some(StudioCaller::Agent),
                    },
                    client,
                    true,
                    &mut out,
                )
                .unwrap();
                let v: serde_json::Value =
                    serde_json::from_str(String::from_utf8(out).unwrap().trim()).unwrap();
                assert_eq!(v["by"], "assistant");
                assert_eq!(v["step"], 2);

                let mut out = Vec::new();
                run_studio(
                    StudioCommand::History {
                        take: "take-1".into(),
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(s.contains("[applied]"), "{s}");
                assert!(s.contains("[undone]"), "{s}");
                assert!(s.contains("you"), "{s}");
                assert!(s.contains("assistant"), "{s}");

                let mut out = Vec::new();
                run_studio(
                    StudioCommand::History {
                        take: "take-1".into(),
                    },
                    client,
                    true,
                    &mut out,
                )
                .unwrap();
                let v: serde_json::Value =
                    serde_json::from_str(String::from_utf8(out).unwrap().trim()).unwrap();
                assert_eq!(v["cursor"], 1);
                assert_eq!(v["steps"][0]["undone"], false);
                assert_eq!(v["steps"][0]["by"], "you");
                assert_eq!(v["steps"][1]["undone"], true);
                assert_eq!(v["steps"][1]["by"], "assistant");
            },
        );

        // 4. studio export-presets & studio export --preset --wait with loudness report & --raw
        run_with_mock(
            |req| match req {
                Request::StudioExportPresets => Response::StudioExportPresets {
                    presets: vec![ExportPresetSummary {
                        id: "youtube-voice-wav".into(),
                        name: "YouTube voice: WAV 24-bit mono (-16 LUFS)".into(),
                        format: "WAV".into(),
                        extension: "wav".into(),
                        lossy: false,
                        needs_ffmpeg: false,
                        available: true,
                        per_track: false,
                        target_lufs_stereo: Some(-16.0),
                        target_lufs_mono: Some(-16.0),
                        ceiling_dbtp: Some(-1.0),
                        settings_summary: vec![],
                    }],
                },
                Request::StudioExportStart {
                    take,
                    preset,
                    format,
                    what,
                    target_dir,
                    edited,
                    by,
                    ..
                } => {
                    assert_eq!(take, "take-1");
                    assert_eq!(format, None);
                    assert_eq!(by, StudioCaller::User);
                    assert!(target_dir.as_ref().is_some_and(|d| d.is_absolute()));
                    if preset.as_deref() == Some("bad-preset") {
                        return Response::Error {
                            message: "Unknown export preset \"bad-preset\".".into(),
                        };
                    }
                    assert_eq!(preset.as_deref(), Some("youtube-voice-wav"));
                    Response::StudioExportJob {
                        job: ExportJobStatus {
                            job_id: "job-preset".into(),
                            take,
                            preset,
                            format: None,
                            what,
                            target_dir: target_dir.unwrap(),
                            edited,
                            state: ExportJobState::Done,
                            stage: Some(ExportStage::Finishing),
                            fraction: 1.0,
                            files_planned: vec![PathBuf::from("/tmp/exp/take-1.wav")],
                            files: vec![ExportFileOutcome {
                                path: PathBuf::from("/tmp/exp/take-1.wav"),
                                part_name: None,
                                bytes: 8192,
                                sample_rate: 48_000,
                                channels: 1,
                                frames: 48_000,
                                loudness: Some(ExportLoudnessReport {
                                    measured_lufs: -20.0,
                                    measured_true_peak_dbtp: -5.0,
                                    target_lufs: -16.0,
                                    ceiling_dbtp: -1.0,
                                    change_db: 4.0,
                                    limited: false,
                                    result_lufs: -16.0,
                                    result_true_peak_dbtp: -1.2,
                                    meets_target: true,
                                }),
                            }],
                            chapter_timestamps_file: None,
                            error: None,
                        },
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(StudioCommand::ExportPresets, client, false, &mut out).unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(s.contains("youtube-voice-wav"), "{s}");

                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Export {
                        take: "take-1".into(),
                        out: PathBuf::from("rel-export"),
                        preset: Some("youtube-voice-wav".into()),
                        what: ExportWhat::Mix,
                        wait: true,
                        raw: true,
                        enhanced: false,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(s.contains("preset: youtube-voice-wav, raw"), "{s}");
                assert!(
                    s.contains("measured -20.0 LUFS -> -16.0 LUFS (target -16.0 LUFS"),
                    "{s}"
                );

                let mut out = Vec::new();
                let err = run_studio(
                    StudioCommand::Export {
                        take: "take-1".into(),
                        out: PathBuf::from("/tmp/exp"),
                        preset: Some("bad-preset".into()),
                        what: ExportWhat::Mix,
                        wait: false,
                        raw: false,
                        enhanced: false,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap_err();
                assert!(err.to_string().contains("studio export-presets"), "{err}");
            },
        );
    }

    #[test]
    fn delete_take_requires_yes_and_prints_trash_path_or_refuses_when_unavailable() {
        let mut g = GlobalFlags::default();
        assert_eq!(
            parse_studio_args(
                ["delete-take", "2026-12-14-take-1"]
                    .into_iter()
                    .map(String::from),
                &mut g,
            )
            .unwrap(),
            StudioCommand::DeleteTake {
                take: "2026-12-14-take-1".into(),
                yes: false,
            }
        );
        assert_eq!(
            parse_studio_args(
                ["delete-take", "2026-12-14-take-1", "--yes"]
                    .into_iter()
                    .map(String::from),
                &mut g,
            )
            .unwrap(),
            StudioCommand::DeleteTake {
                take: "2026-12-14-take-1".into(),
                yes: true,
            }
        );

        run_with_mock(
            |req| match req {
                Request::StudioTrashTake { take, permanent } => {
                    assert!(!permanent, "CLI must never silently permanently delete");
                    if take == "no-trash-take" {
                        Response::StudioTrashUnavailable {
                            take,
                            reason: "Trash directory is read-only.".into(),
                        }
                    } else {
                        Response::StudioTakeRemoved {
                            trash_path: Some(PathBuf::from(format!("/tmp/Trash/files/{take}"))),
                            trash_entry: Some(take.clone()),
                            take,
                            permanent: false,
                        }
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                // Without --yes: refused locally without touching daemon.
                let mut out = Vec::new();
                let err = run_studio(
                    StudioCommand::DeleteTake {
                        take: "2026-12-14-take-1".into(),
                        yes: false,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap_err();
                assert!(err.to_string().contains("--yes"), "{err}");

                // With --yes (human): prints Trash destination clearly.
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::DeleteTake {
                        take: "2026-12-14-take-1".into(),
                        yes: true,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(
                    s.contains("Moved take '2026-12-14-take-1' to Trash (/tmp/Trash/files/2026-12-14-take-1)"),
                    "{s}"
                );

                // With --yes (--json): emits JSON with trash_path and permanent: false.
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::DeleteTake {
                        take: "2026-12-14-take-2".into(),
                        yes: true,
                    },
                    client,
                    true,
                    &mut out,
                )
                .unwrap();
                let v: serde_json::Value = serde_json::from_slice(&out).expect("valid JSON line");
                assert_eq!(v["take"], "2026-12-14-take-2");
                assert_eq!(v["trash_path"], "/tmp/Trash/files/2026-12-14-take-2");
                assert_eq!(v["permanent"], false);

                // When Trash is unavailable: fails cleanly without permanent delete.
                let mut out = Vec::new();
                let err = run_studio(
                    StudioCommand::DeleteTake {
                        take: "no-trash-take".into(),
                        yes: true,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap_err();
                assert!(err.to_string().contains("Trash is unavailable"), "{err}");
            },
        );
    }

    fn detail_with(
        markers: &[u64],
        line_takes: Vec<nv_ipc::LineTakesGroup>,
        cuts: Vec<StudioCut>,
    ) -> StudioTakeDetail {
        StudioTakeDetail {
            summary: StudioTakeSummary {
                id: "take-1".into(),
                name: "Episode 1".into(),
                path: PathBuf::from("/tmp/take-1"),
                started_iso: "2026-12-13T09:00:00".into(),
                stopped_iso: None,
                rate: 48_000,
                frames: 480_000,
                duration_secs: 10.0,
                edited_frames: 480_000,
                edited_duration_secs: 10.0,
                channels: 1,
                tracks: vec![],
                state: StudioTakeState::Recording,
                size_bytes: 0,
                marker_count: markers.len(),
                pause_count: 1,
                has_edits: !cuts.is_empty(),
                edits_version: None,
            },
            markers: markers
                .iter()
                .enumerate()
                .map(|(i, f)| StudioMarker {
                    id: format!("m{i}"),
                    frame: *f,
                    kind: StudioMarkerKind::User,
                    label: String::new(),
                    by: None,
                })
                .collect(),
            pauses: vec![],
            edits: nv_ipc::StudioEditState {
                cuts,
                ..Default::default()
            },
            script_parts: Vec::new(),
            line_takes,
            room_tone: None,
            early_speech: None,
        }
    }

    fn cut(from: u64, to: u64) -> StudioCut {
        StudioCut {
            id: "c1".into(),
            from,
            to,
            why: "count-in".into(),
            by: StudioCaller::User,
            step: 1,
        }
    }

    #[test]
    fn pick_up_goes_to_the_line_start_then_the_last_marker_before_the_pause() {
        let line = nv_ipc::LineTakesGroup {
            line_id: "L-2".into(),
            line_index: 1,
            text: "Hi".into(),
            takes: vec![nv_ipc::LineTake {
                take_no: 1,
                from_frame: 30_000,
                to_frame: 40_000,
                duration_secs: 0.2,
                chosen: true,
            }],
        };
        let d = detail_with(&[10_000, 50_000, 90_000], vec![line], vec![]);
        assert_eq!(
            pick_up_point(&d, Some("L-2"), 80_000),
            Some((30_000, "start of the line"))
        );
        // A line that began after the pause point is ignored; the marker before it wins.
        assert_eq!(
            pick_up_point(&d, Some("L-2"), 20_000),
            Some((10_000, "last marker"))
        );
        assert_eq!(
            pick_up_point(&d, None, 80_000),
            Some((50_000, "last marker"))
        );
        assert_eq!(pick_up_point(&d, None, 10_000), None);
        assert_eq!(
            pick_up_point(&detail_with(&[], vec![], vec![]), None, 80_000),
            None
        );
    }

    #[test]
    fn edited_time_maps_past_cuts_to_raw_frames() {
        let cuts = vec![cut(100, 250), cut(1_000, 1_100)];
        assert_eq!(edited_to_raw_frame(&cuts, 50, false), 50);
        // At the seam a start lands after the cut and an end stays before it.
        assert_eq!(edited_to_raw_frame(&cuts, 100, false), 250);
        assert_eq!(edited_to_raw_frame(&cuts, 100, true), 100);
        assert_eq!(edited_to_raw_frame(&cuts, 500, false), 650);
        assert_eq!(edited_to_raw_frame(&cuts, 900, false), 1_150);
        assert_eq!(edited_to_raw_frame(&[], 900, false), 900);
        // The 3 s count-in cut shifts everything by 3 s.
        assert_eq!(
            edited_to_raw_frame(&[cut(0, 144_000)], 48_000, false),
            192_000
        );
    }

    #[test]
    fn edited_flag_parses_for_cut_and_marker_and_needs_at_ms() {
        let cmd = |args: &[&str]| parse_args(s(args)).map(|p| p.command);
        assert_eq!(
            cmd(&["studio", "cut", "t", "1", "2", "--edited"]).unwrap(),
            Command::Studio(StudioCommand::Cut {
                take: "t".into(),
                from_secs: 1.0,
                to_secs: 2.0,
                why: None,
                edited: true,
            })
        );
        assert_eq!(
            cmd(&["studio", "marker", "--at-ms", "500", "--edited"]).unwrap(),
            Command::Studio(StudioCommand::Marker {
                label: None,
                at_ms: Some(500),
                edited: true,
            })
        );
        assert!(cmd(&["studio", "marker", "--edited"]).is_err());
    }

    #[test]
    fn resume_preroll_is_parsed_checked_and_sent() {
        let cmd = |args: &[&str]| parse_args(s(args)).map(|p| p.command);
        assert_eq!(
            cmd(&["studio", "resume", "--preroll", "3.5"]).unwrap(),
            Command::Studio(StudioCommand::Resume {
                mode: ResumeMode::Here,
                preroll_secs: 3.5,
            })
        );
        assert!(cmd(&["studio", "resume", "--preroll", "11"]).is_err());
        assert!(cmd(&["studio", "resume", "--preroll", "x"]).is_err());
        assert_eq!(
            build_resume_request(ResumeMode::Here, None, 2.0),
            Request::StudioRequestResume {
                mode: ResumeMode::Here,
                pick_up_from: None,
                preroll_secs: 2.0,
            }
        );
    }

    #[test]
    fn export_to_a_file_path_names_the_result_after_the_file() {
        let req = |out: &str| {
            build_export_request("t".into(), Path::new(out), None, ExportWhat::Mix, true)
        };
        let base = |r: Request| match r {
            Request::StudioExportStart { base_name, .. } => base_name,
            other => panic!("{other:?}"),
        };
        assert_eq!(base(req("./x/episode.mp3")), Some("episode".into()));
        assert_eq!(base(req("episode.wav")), Some("episode".into()));
        assert_eq!(base(req("/tmp/exports")), None);
    }

    #[test]
    fn auto_pause_command_parses_and_keeps_what_is_not_named() {
        let cmd = |args: &[&str]| parse_args(s(args)).map(|p| p.command);
        assert_eq!(
            cmd(&["studio", "auto-pause"]).unwrap(),
            Command::Studio(StudioCommand::AutoPause {
                tx_dropout: None,
                silence_secs: None,
                script_end: None,
            })
        );
        assert_eq!(
            cmd(&[
                "studio",
                "auto-pause",
                "--silence",
                "30",
                "--script-end",
                "off",
                "--tx-dropout",
                "on"
            ])
            .unwrap(),
            Command::Studio(StudioCommand::AutoPause {
                tx_dropout: Some(true),
                silence_secs: Some(Some(30)),
                script_end: Some(false),
            })
        );
        assert_eq!(
            cmd(&["studio", "auto-pause", "--silence", "off"]).unwrap(),
            Command::Studio(StudioCommand::AutoPause {
                tx_dropout: None,
                silence_secs: Some(None),
                script_end: None,
            })
        );
        for bad in [
            ["--silence", "5"],
            ["--silence", "301"],
            ["--tx-dropout", "maybe"],
        ] {
            let mut a = vec!["studio", "auto-pause"];
            a.extend(bad);
            assert!(cmd(&a).is_err(), "{bad:?}");
        }
        let current = AutoPauseConfig {
            tx_dropout: true,
            silence_secs: Some(60),
            script_end: true,
        };
        assert_eq!(
            build_auto_pause_request(current, None, Some(None), Some(false)),
            Request::StudioSetAutoPause {
                config: AutoPauseConfig {
                    tx_dropout: true,
                    silence_secs: None,
                    script_end: false,
                },
            }
        );
        let text = format_auto_pause(&current);
        assert!(
            text.contains("after 60 s") && text.contains("always on"),
            "{text}"
        );
    }

    #[test]
    fn resume_pick_up_fetches_the_last_marker_and_sends_it() {
        run_with_mock(
            |req| match req {
                Request::StudioStatus => Response::StudioStatus {
                    status: StudioStatus {
                        state: StudioTransportState::Paused,
                        take_id: Some("take-1".into()),
                        position_frames: 80_000,
                        ..StudioStatus::default()
                    },
                },
                Request::StudioGetTake { .. } => Response::StudioTake {
                    take: detail_with(&[10_000, 50_000, 90_000], vec![], vec![]),
                },
                Request::StudioPrompterStatus => Response::StudioPrompter {
                    state: PrompterState::default(),
                },
                Request::StudioRequestResume {
                    mode,
                    pick_up_from,
                    preroll_secs,
                } => {
                    assert_eq!(mode, ResumeMode::PickUp);
                    assert_eq!(pick_up_from, Some(50_000));
                    assert_eq!(preroll_secs, 2.0);
                    Response::StudioPending {
                        pending: PendingConfirmation {
                            id: "p-pick".into(),
                            action: PendingAction::ResumeRecording {
                                mode,
                                pick_up_from,
                                preroll_secs,
                            },
                            requested_by: StudioCaller::User,
                            client: "cli".into(),
                            summary: "Pick up".into(),
                            created_at: "2026-12-13T10:01:00".into(),
                            expires_in_secs: Some(60),
                            state: PendingState::Pending,
                        },
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Resume {
                        mode: ResumeMode::PickUp,
                        preroll_secs: 2.0,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                assert!(String::from_utf8(out).unwrap().contains("p-pick"));
            },
        );
    }

    #[test]
    fn resume_pick_up_without_a_marker_says_what_to_do() {
        run_with_mock(
            |req| match req {
                Request::StudioStatus => Response::StudioStatus {
                    status: StudioStatus {
                        take_id: Some("take-1".into()),
                        position_frames: 80_000,
                        ..StudioStatus::default()
                    },
                },
                Request::StudioGetTake { .. } => Response::StudioTake {
                    take: detail_with(&[], vec![], vec![]),
                },
                Request::StudioPrompterStatus => Response::StudioPrompter {
                    state: PrompterState::default(),
                },
                other => panic!("must not send {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                let err = run_studio(
                    StudioCommand::Resume {
                        mode: ResumeMode::PickUp,
                        preroll_secs: 0.0,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap_err();
                assert!(err.to_string().contains("add a marker first"), "{err}");
            },
        );
    }

    #[test]
    fn cut_edited_converts_through_the_cuts_of_the_take() {
        run_with_mock(
            |req| match req {
                Request::StudioGetTake { .. } => Response::StudioTake {
                    // A 3 s count-in is cut at the start.
                    take: detail_with(&[], vec![], vec![cut(0, 144_000)]),
                },
                Request::StudioEditApply { ops, .. } => {
                    assert_eq!(
                        ops,
                        vec![StudioEditOp::Cut {
                            from: 192_000,
                            to: 240_000,
                            why: "you".into(),
                        }]
                    );
                    Response::StudioEditApplied {
                        take: "take-1".into(),
                        applied: StudioEditApplied {
                            version: 2,
                            step: 2,
                            by: StudioCaller::User,
                            label: "Cut".into(),
                            edited_frames: 100,
                        },
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Cut {
                        take: "take-1".into(),
                        from_secs: 1.0,
                        to_secs: 2.0,
                        why: None,
                        edited: true,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
            },
        );
    }

    #[test]
    fn hit_commands_parse_and_send_places_from_0() {
        let mut g = GlobalFlags::default();
        let parse = |a: &[&str]| {
            parse_studio_args(a.iter().map(|s| s.to_string()), &mut GlobalFlags::default())
        };
        assert_eq!(
            parse(&["hit", "remove", "take-1", "2", "3"]).unwrap(),
            StudioCommand::Hit {
                action: HitAction::Remove,
                take: "take-1".into(),
                hits: vec![2, 3],
            }
        );
        assert_eq!(
            parse(&["hit", "undo", "take-1"]).unwrap(),
            StudioCommand::Hit {
                action: HitAction::Undo,
                take: "take-1".into(),
                hits: vec![],
            }
        );
        for bad in [
            &["hit"][..],
            &["hit", "remove", "take-1"],
            &["hit", "remove", "take-1", "0"],
            &["hit", "list", "take-1", "1"],
            &["hit", "move", "take-1", "1"],
        ] {
            let err = parse_studio_args(bad.iter().map(|s| s.to_string()), &mut g).unwrap_err();
            assert!(err.contains("hit"), "{err}");
        }
        run_with_mock(
            |req| match req {
                Request::StudioSoundboardHitsEdit {
                    take,
                    remove,
                    restore,
                    undo,
                    wait,
                    by,
                } => {
                    assert_eq!(
                        (remove, restore, undo, wait),
                        (vec![1], vec![], false, true)
                    );
                    assert_eq!(by, StudioCaller::User);
                    Response::StudioSoundboardHitsJob {
                        job_id: "hits-1".into(),
                        take,
                        done: true,
                        note: Some("A new version of the mix.".into()),
                    }
                }
                Request::StudioListSoundboardHits { take } => Response::StudioSoundboardHits {
                    take,
                    rate: 48_000,
                    hits: vec![],
                    can_undo: true,
                },
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Hit {
                        action: HitAction::Remove,
                        take: "take-1".into(),
                        hits: vec![2],
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(s.contains("A new version of the mix."), "{s}");
            },
        );
    }

    #[test]
    fn rename_parses_and_sends_the_new_name() {
        let mut g = GlobalFlags::default();
        assert_eq!(
            parse_studio_args(
                ["rename", "2026-12-14-take-1", "Episode 2"]
                    .into_iter()
                    .map(String::from),
                &mut g,
            )
            .unwrap(),
            StudioCommand::Rename {
                take: "2026-12-14-take-1".into(),
                name: "Episode 2".into(),
            }
        );
        for bad in [&["rename", "take-1"][..], &["rename", "take-1", "a", "b"]] {
            let err = parse_studio_args(bad.iter().map(|s| s.to_string()), &mut g).unwrap_err();
            assert!(err.contains("studio rename <take> <name>"), "{err}");
        }
        run_with_mock(
            |req| match req {
                Request::StudioRenameTake { take, name } => {
                    assert_eq!(take, "take-1");
                    assert_eq!(name, "Episode 2");
                    Response::StudioTake {
                        take: StudioTakeDetail {
                            summary: StudioTakeSummary {
                                id: take,
                                name,
                                path: PathBuf::from("/tmp/take-1"),
                                started_iso: "2026-12-13T09:00:00".into(),
                                stopped_iso: None,
                                rate: 48_000,
                                frames: 0,
                                duration_secs: 0.0,
                                edited_frames: 0,
                                edited_duration_secs: 0.0,
                                channels: 1,
                                tracks: vec![],
                                state: StudioTakeState::Complete,
                                size_bytes: 0,
                                marker_count: 0,
                                pause_count: 0,
                                has_edits: false,
                                edits_version: None,
                            },
                            markers: vec![],
                            pauses: vec![],
                            edits: Default::default(),
                            script_parts: Vec::new(),
                            line_takes: vec![],
                            room_tone: None,
                            early_speech: None,
                        },
                    }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_studio(
                    StudioCommand::Rename {
                        take: "take-1".into(),
                        name: "Episode 2".into(),
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(s.contains("Renamed take 'take-1' to \"Episode 2\""), "{s}");
            },
        );
    }
}
