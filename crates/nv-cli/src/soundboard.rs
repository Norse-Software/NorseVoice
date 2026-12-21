//! Soundboard CLI subcommands (`norse-voice-ctl soundboard ...`, D17.33, SB5).
//!
//! All safety rules (RustGuard `audio.soundboard`, playback-only engine lease, 5 s idle shutdown)
//! live in `norse-voiced`; this module only parses arguments, resolves slot/bank targets, and
//! formats responses and watch events.

use crate::args::{GlobalFlags, parse_global_flag, parse_ms, parse_toggle_flag, take_flag_value};
use nv_ipc::{
    Client, Event, Request, Response, SoundboardBank, SoundboardClipInfoPatch,
    SoundboardImportReport, SoundboardLibraryClip, SoundboardLoudnessBasis, SoundboardPad,
    SoundboardRecipe, SoundboardSkipReason, SoundboardStatus, SoundboardSynthParams, StudioCaller,
};
use serde::Serialize;
use std::io::{self, Write};

pub const SOUNDBOARD_HELP: &str = "\
norse-voice-ctl soundboard: control the Soundboard through the Norse Voice service

Usage: norse-voice-ctl [--json] [--socket <path>] soundboard <command>

Soundboard commands:
  list [--bank <id|index>]         List soundboard banks, pads, loudness, and status
  play <slot|pad-id> [--bank <id|index>] [--cue]
                                   Trigger a pad (1-based slot or pad id; --cue plays to headphones only)
  stop <slot|pad-id> [--bank <id|index>] [--fade-ms <ms>]
                                   Stop one playing pad with optional fade-out
  stop-all [--fade-ms <ms>]        Stop all playing soundboard pads
  level [--gain-db <db>] [--mute on|off] [--duck on|off] [--cue on|off] [--virtual on|off]
                                   Show or update soundboard bus gain, mute, ducking, and cue (--virtual on needs Norse Voice Mix on)
  bank [<n|next|prev|id>]          Show banks or switch the active soundboard bank
  retry                            Switch the soundboard back on after it was turned off, and clear
                                   the marks on pads whose file was missing
  import <file|folder> [--bank <id|index>] [--new-banks] [--link] [--max-files <n>]
         [--license <text>] [--author <text>] [--source-url <url>] [--tag <tag>]...
                                   Add one sound, or every audio file in a folder (recursively, at most
                                   256, the same sound once) onto free pads. --new-banks makes new
                                   banks when the bank is full. The info goes on every imported clip
  export-bank <bank> <folder>      Write a bank as a folder (bank.toml and clips/); the folder must be new or empty
  import-bank <folder>             Add a bank folder made by export-bank as a new bank
  library [--query <text>] [--tag <tag>]
                                   List the clips with license, author, source, and tags
  put <sha256> [--bank <id|index>] [--slot <1-16>]
                                   Put a sound from the library on an empty pad (the first empty slot
                                   of the bank by default); a pad that is not empty is never replaced
  clip-info <sha256> [--license <text>] [--author <text>] [--source-url <url>] [--tags <a,b,c>]
                                   Set the info of a clip (a single - clears a field)
  credits [--bank <id|index>]      Print the credit text for the CC BY sounds on the board
  recipes                          List the recipes of 'Generate a sound' and the limits of their controls
  generate <recipe> [--length <ms>] [--pitch <semitones>] [--brightness <0-100>]
           [--bank <id|index>] [--slot <1-16>] [--library-only] [--preview]
                                   Make a sound from a recipe (censor-beep, countdown, ding, swoosh, ...)
                                   by code, no download. It goes into the library (license 'CC0,
                                   generated with Norse Voice') and on an empty pad, or only into the
                                   library with --library-only. --preview plays it in the headphones
                                   only and stores nothing. Pitch -12 to 12 (0 = the recipe's own),
                                   brightness 0 to 100 (50 = the recipe's own)
  help                             Show this help

Global options (--json, --socket <path>, -h/--help, -V/--version) may appear anywhere.
";

/// Target bank selector for `norse-voice-ctl soundboard bank`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BankTarget {
    /// 1-based bank index (`1..=8`).
    Number(u8),
    /// Next bank after the current active bank.
    Next,
    /// Previous bank before the current active bank.
    Prev,
    /// Explicit bank identifier.
    Id(String),
}

/// Parsed `norse-voice-ctl soundboard ...` subcommand.
#[derive(Debug, PartialEq)]
pub enum SoundboardCommand {
    List {
        bank: Option<String>,
    },
    Play {
        target: String,
        bank: Option<String>,
        cue_only: bool,
    },
    Stop {
        target: String,
        bank: Option<String>,
        fade_ms: Option<u64>,
    },
    StopAll {
        fade_ms: Option<u64>,
    },
    Level {
        gain_db: Option<f32>,
        mute: Option<bool>,
        duck: Option<bool>,
        cue_only: Option<bool>,
        send_to_virtual_source: Option<bool>,
    },
    Bank {
        target: Option<BankTarget>,
    },
    Retry,
    Import {
        path: String,
        bank: Option<String>,
        new_banks: bool,
        link_only: bool,
        max_files: Option<u32>,
        info: SoundboardClipInfoPatch,
    },
    ExportBank {
        bank: String,
        folder: String,
    },
    ImportBank {
        folder: String,
    },
    Library {
        query: Option<String>,
        tag: Option<String>,
    },
    Put {
        sha256: String,
        bank: Option<String>,
        /// 1-based, as in `play`.
        slot: Option<u8>,
    },
    ClipInfo {
        sha256: String,
        info: SoundboardClipInfoPatch,
    },
    Credits {
        bank: Option<String>,
    },
    /// The recipes of "Generate a sound…".
    Recipes,
    /// Make a sound from a recipe (D17.44).
    Generate {
        recipe: String,
        params: SoundboardSynthParams,
        bank: Option<String>,
        /// 1-based, as in `play`.
        slot: Option<u8>,
        library_only: bool,
        /// Play in the headphones only; store nothing.
        preview: bool,
    },
    Help,
}

/// Parses everything after the `soundboard` keyword.
pub fn parse_soundboard_args<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let sub = loop {
        let Some(token) = args.next() else {
            return Ok(SoundboardCommand::Help);
        };
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'soundboard'. Run 'norse-voice-ctl soundboard --help' to see the options."
            ));
        }
        break token;
    };

    if globals.help {
        return Ok(SoundboardCommand::Help);
    }

    let cmd = match sub.as_str() {
        "help" => {
            reject_extra_args("soundboard help", args, globals)?;
            SoundboardCommand::Help
        }
        "list" => parse_list(args, globals)?,
        "play" => parse_play(args, globals)?,
        "stop" => parse_stop(args, globals)?,
        "stop-all" => parse_stop_all(args, globals)?,
        "level" => parse_level(args, globals)?,
        "bank" => parse_bank(args, globals)?,
        "retry" => {
            reject_extra_args("soundboard retry", args, globals)?;
            SoundboardCommand::Retry
        }
        "import" => parse_import(args, globals)?,
        "export-bank" => parse_export_bank(args, globals)?,
        "import-bank" => parse_import_bank(args, globals)?,
        "library" => parse_library(args, globals)?,
        "put" => parse_put(args, globals)?,
        "clip-info" => parse_clip_info(args, globals)?,
        "credits" => parse_credits(args, globals)?,
        "recipes" => {
            reject_extra_args("soundboard recipes", args, globals)?;
            SoundboardCommand::Recipes
        }
        "generate" => parse_generate(args, globals)?,
        other => {
            return Err(format!(
                "Unknown soundboard command '{other}'. Run 'norse-voice-ctl soundboard --help' for the list of soundboard commands."
            ));
        }
    };

    if globals.help {
        return Ok(SoundboardCommand::Help);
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
                "Unknown option '{token}' for '{name}'. Run 'norse-voice-ctl soundboard --help' to see the options."
            ));
        }
        return Err(format!("'{name}' takes no arguments, but got '{token}'."));
    }
    Ok(())
}

fn parse_list<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let mut bank = None;

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--bank", &mut args, "a bank id or number")? {
            bank = Some(val);
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'soundboard list'. Run 'norse-voice-ctl soundboard --help' to see the options."
            ));
        } else {
            return Err(format!(
                "'soundboard list' takes no positional arguments, but got '{token}'."
            ));
        }
    }

    Ok(SoundboardCommand::List { bank })
}

fn parse_play<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let mut bank = None;
    let mut cue_only = false;
    let mut pos = Vec::new();

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--bank", &mut args, "a bank id or number")? {
            bank = Some(val);
        } else if token == "--cue" {
            cue_only = true;
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'soundboard play'. Run 'norse-voice-ctl soundboard --help' to see the options."
            ));
        } else {
            pos.push(token);
        }
    }

    if globals.help || globals.version {
        return Ok(SoundboardCommand::Help);
    }

    let got = pos.len();
    let [target]: [String; 1] = pos.try_into().map_err(|_| {
        let problem = if got < 1 {
            "is missing arguments"
        } else {
            "got too many arguments"
        };
        format!(
            "'soundboard play' {problem}. Usage: norse-voice-ctl soundboard play <slot|pad-id> [--bank <id|index>] [--cue]"
        )
    })?;

    if target.trim().is_empty() {
        return Err("'soundboard play' needs a non-empty slot number or pad id.".into());
    }

    Ok(SoundboardCommand::Play {
        target,
        bank,
        cue_only,
    })
}

fn parse_stop<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let mut bank = None;
    let mut fade_ms = None;
    let mut pos = Vec::new();

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--bank", &mut args, "a bank id or number")? {
            bank = Some(val);
        } else if let Some(val) = take_flag_value(&token, "--fade-ms", &mut args, "milliseconds")? {
            fade_ms = Some(parse_ms(&val, "--fade-ms")?);
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'soundboard stop'. Run 'norse-voice-ctl soundboard --help' to see the options."
            ));
        } else {
            pos.push(token);
        }
    }

    if globals.help || globals.version {
        return Ok(SoundboardCommand::Help);
    }

    let got = pos.len();
    let [target]: [String; 1] = pos.try_into().map_err(|_| {
        let problem = if got < 1 {
            "is missing arguments"
        } else {
            "got too many arguments"
        };
        format!(
            "'soundboard stop' {problem}. Usage: norse-voice-ctl soundboard stop <slot|pad-id> [--bank <id|index>] [--fade-ms <ms>]"
        )
    })?;

    if target.trim().is_empty() {
        return Err("'soundboard stop' needs a non-empty slot number or pad id.".into());
    }

    Ok(SoundboardCommand::Stop {
        target,
        bank,
        fade_ms,
    })
}

fn parse_stop_all<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let mut fade_ms = None;

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--fade-ms", &mut args, "milliseconds")? {
            fade_ms = Some(parse_ms(&val, "--fade-ms")?);
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'soundboard stop-all'. Run 'norse-voice-ctl soundboard --help' to see the options."
            ));
        } else {
            return Err(format!(
                "'soundboard stop-all' takes no positional arguments, but got '{token}'."
            ));
        }
    }

    Ok(SoundboardCommand::StopAll { fade_ms })
}

fn parse_level<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let mut gain_db = None;
    let mut mute = None;
    let mut duck = None;
    let mut cue_only = None;
    let mut send_to_virtual_source = None;

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--gain-db", &mut args, "a dB number")? {
            gain_db = Some(parse_db(&val, "--gain-db")?);
        } else if let Some(val) = take_flag_value(&token, "--mute", &mut args, "'on' or 'off'")? {
            mute = Some(parse_toggle_flag(&val, "--mute")?);
        } else if let Some(val) = take_flag_value(&token, "--duck", &mut args, "'on' or 'off'")? {
            duck = Some(parse_toggle_flag(&val, "--duck")?);
        } else if let Some(val) = take_flag_value(&token, "--cue", &mut args, "'on' or 'off'")? {
            cue_only = Some(parse_toggle_flag(&val, "--cue")?);
        } else if let Some(val) = take_flag_value(&token, "--virtual", &mut args, "'on' or 'off'")?
        {
            // The service refuses 'on' while Norse Voice Mix is off (D17.54).
            send_to_virtual_source = Some(parse_toggle_flag(&val, "--virtual")?);
        } else if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'soundboard level'. Run 'norse-voice-ctl soundboard --help' to see the options."
            ));
        } else {
            return Err(format!(
                "'soundboard level' takes no positional arguments, but got '{token}'."
            ));
        }
    }

    Ok(SoundboardCommand::Level {
        gain_db,
        mute,
        duck,
        cue_only,
        send_to_virtual_source,
    })
}

fn parse_bank<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let mut pos = Vec::new();

    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token.starts_with("--") {
            return Err(format!(
                "Unknown option '{token}' for 'soundboard bank'. Run 'norse-voice-ctl soundboard --help' to see the options."
            ));
        }
        pos.push(token);
    }

    if globals.help || globals.version {
        return Ok(SoundboardCommand::Help);
    }

    if pos.len() > 1 {
        return Err(
            "'soundboard bank' got too many arguments. Usage: norse-voice-ctl soundboard bank [<n|next|prev|id>]".into(),
        );
    }

    let target = pos
        .into_iter()
        .next()
        .map(|raw| parse_bank_target(&raw))
        .transpose()?;

    Ok(SoundboardCommand::Bank { target })
}

fn parse_bank_target(raw: &str) -> Result<BankTarget, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(
            "'soundboard bank' needs a non-empty bank number, 'next', 'prev', or id.".into(),
        );
    }
    match text.to_ascii_lowercase().as_str() {
        "next" => Ok(BankTarget::Next),
        "prev" => Ok(BankTarget::Prev),
        _ if text.chars().all(|c| c.is_ascii_digit()) => {
            let n = text.parse::<u8>().ok().filter(|n| (1..=8).contains(n));
            match n {
                Some(n) => Ok(BankTarget::Number(n)),
                None => Err(format!(
                    "'{raw}' is not a valid bank number. Use 1..=8, 'next', 'prev', or a bank id."
                )),
            }
        }
        _ => Ok(BankTarget::Id(text.to_owned())),
    }
}

/// Reads the `--license`, `--author`, `--source-url` and `--tag(s)` flags into `info`. Returns
/// `Ok(true)` when `token` was one of them.
fn take_info_flag<I: Iterator<Item = String>>(
    token: &str,
    args: &mut I,
    info: &mut SoundboardClipInfoPatch,
) -> Result<bool, String> {
    // A single "-" clears the field (an empty value is not accepted on a command line).
    let clear = |v: String| if v == "-" { String::new() } else { v };
    if let Some(v) = take_flag_value(token, "--license", args, "a license such as CC0")? {
        info.license = Some(clear(v));
    } else if let Some(v) = take_flag_value(token, "--author", args, "an author name")? {
        info.author = Some(clear(v));
    } else if let Some(v) = take_flag_value(token, "--source-url", args, "an http(s) link")? {
        info.source_url = Some(clear(v));
    } else if let Some(v) = take_flag_value(token, "--tag", args, "a tag")? {
        info.tags.get_or_insert_with(Vec::new).push(v);
    } else if let Some(v) = take_flag_value(token, "--tags", args, "tags separated by commas")? {
        let tags = info.tags.get_or_insert_with(Vec::new);
        if v != "-" {
            tags.extend(v.split(',').map(str::to_owned));
        }
    } else {
        return Ok(false);
    }
    Ok(true)
}

fn unknown_option(token: &str, name: &str) -> String {
    format!(
        "Unknown option '{token}' for 'soundboard {name}'. Run 'norse-voice-ctl soundboard --help' to see the options."
    )
}

fn one_positional(
    mut pos: Vec<String>,
    name: &str,
    usage: &str,
    what: &str,
) -> Result<String, String> {
    if pos.len() != 1 {
        return Err(format!(
            "'soundboard {name}' needs {what}. Usage: norse-voice-ctl soundboard {usage}"
        ));
    }
    let value = pos.remove(0);
    if value.trim().is_empty() {
        return Err(format!("'soundboard {name}' needs a non-empty {what}."));
    }
    Ok(value)
}

fn parse_import<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let mut bank = None;
    let mut new_banks = false;
    let mut link_only = false;
    let mut max_files = None;
    let mut info = SoundboardClipInfoPatch::default();
    let mut pos = Vec::new();
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(val) = take_flag_value(&token, "--bank", &mut args, "a bank id or number")? {
            bank = Some(val);
        } else if let Some(val) =
            take_flag_value(&token, "--max-files", &mut args, "a number from 1 to 256")?
        {
            let n: u32 = val
                .trim()
                .parse()
                .ok()
                .filter(|n| (1..=256).contains(n))
                .ok_or_else(|| {
                    format!("'{val}' is not a number from 1 to 256 for '--max-files'.")
                })?;
            max_files = Some(n);
        } else if take_info_flag(&token, &mut args, &mut info)? {
        } else if token == "--new-banks" {
            new_banks = true;
        } else if token == "--link" {
            link_only = true;
        } else if token.starts_with("--") {
            return Err(unknown_option(&token, "import"));
        } else {
            pos.push(token);
        }
    }
    if globals.help || globals.version {
        return Ok(SoundboardCommand::Help);
    }
    let path = one_positional(
        pos,
        "import",
        "import <file|folder> [--bank <id|index>] [--new-banks] [--link] [--max-files <n>]",
        "one file or folder",
    )?;
    Ok(SoundboardCommand::Import {
        path,
        bank,
        new_banks,
        link_only,
        max_files,
        info,
    })
}

fn parse_export_bank<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let mut pos = Vec::new();
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token.starts_with("--") {
            return Err(unknown_option(&token, "export-bank"));
        }
        pos.push(token);
    }
    if globals.help || globals.version {
        return Ok(SoundboardCommand::Help);
    }
    let [bank, folder]: [String; 2] = pos.try_into().map_err(|_| {
        "'soundboard export-bank' needs a bank and a folder. Usage: norse-voice-ctl soundboard export-bank <bank> <folder>"
            .to_owned()
    })?;
    if bank.trim().is_empty() || folder.trim().is_empty() {
        return Err("'soundboard export-bank' needs a non-empty bank and folder.".into());
    }
    Ok(SoundboardCommand::ExportBank { bank, folder })
}

fn parse_import_bank<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let mut pos = Vec::new();
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if token.starts_with("--") {
            return Err(unknown_option(&token, "import-bank"));
        }
        pos.push(token);
    }
    if globals.help || globals.version {
        return Ok(SoundboardCommand::Help);
    }
    let folder = one_positional(pos, "import-bank", "import-bank <folder>", "one folder")?;
    Ok(SoundboardCommand::ImportBank { folder })
}

fn parse_library<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let (mut query, mut tag) = (None, None);
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(v) = take_flag_value(&token, "--query", &mut args, "text to search for")? {
            query = Some(v);
        } else if let Some(v) = take_flag_value(&token, "--tag", &mut args, "a tag")? {
            tag = Some(v);
        } else if token.starts_with("--") {
            return Err(unknown_option(&token, "library"));
        } else {
            return Err(format!(
                "'soundboard library' takes no positional arguments, but got '{token}'."
            ));
        }
    }
    Ok(SoundboardCommand::Library { query, tag })
}

fn parse_put<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let (mut bank, mut slot) = (None, None);
    let mut pos = Vec::new();
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(v) = take_flag_value(&token, "--bank", &mut args, "a bank id or number")? {
            bank = Some(v);
        } else if let Some(v) = take_flag_value(&token, "--slot", &mut args, "a slot from 1 to 16")?
        {
            let n: u8 = v
                .trim()
                .parse()
                .ok()
                .filter(|n| (1..=16).contains(n))
                .ok_or_else(|| format!("'{v}' is not a slot from 1 to 16 for '--slot'."))?;
            slot = Some(n);
        } else if token.starts_with("--") {
            return Err(unknown_option(&token, "put"));
        } else {
            pos.push(token);
        }
    }
    if globals.help || globals.version {
        return Ok(SoundboardCommand::Help);
    }
    let sha256 = one_positional(
        pos,
        "put",
        "put <sha256> [--bank <id|index>] [--slot <1-16>]",
        "the clip's sha256 (see 'soundboard library')",
    )?;
    Ok(SoundboardCommand::Put { sha256, bank, slot })
}

fn parse_generate<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let (mut bank, mut slot) = (None, None);
    let mut params = SoundboardSynthParams::default();
    let (mut library_only, mut preview) = (false, false);
    let mut pos = Vec::new();
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(v) = take_flag_value(&token, "--bank", &mut args, "a bank id or number")? {
            bank = Some(v);
        } else if let Some(v) = take_flag_value(&token, "--slot", &mut args, "a slot from 1 to 16")?
        {
            let n: u8 = v
                .trim()
                .parse()
                .ok()
                .filter(|n| (1..=16).contains(n))
                .ok_or_else(|| format!("'{v}' is not a slot from 1 to 16 for '--slot'."))?;
            slot = Some(n);
        } else if let Some(v) =
            take_flag_value(&token, "--length", &mut args, "a length in milliseconds")?
        {
            let ms = parse_ms(&v, "--length")?;
            params.length_ms = Some(u32::try_from(ms).map_err(|_| {
                format!("'{v}' is too long for '--length'; see 'soundboard recipes'.")
            })?);
        } else if let Some(v) =
            take_flag_value(&token, "--pitch", &mut args, "semitones from -12 to 12")?
        {
            params.pitch = Some(parse_range(&v, "--pitch", -12.0, 12.0)?);
        } else if let Some(v) =
            take_flag_value(&token, "--brightness", &mut args, "a number from 0 to 100")?
        {
            params.brightness = Some(parse_range(&v, "--brightness", 0.0, 100.0)?);
        } else if token == "--library-only" {
            library_only = true;
        } else if token == "--preview" {
            preview = true;
        } else if token.starts_with("--") {
            return Err(unknown_option(&token, "generate"));
        } else {
            pos.push(token);
        }
    }
    if globals.help || globals.version {
        return Ok(SoundboardCommand::Help);
    }
    let recipe = one_positional(
        pos,
        "generate",
        "generate <recipe> [--length <ms>] [--pitch <semitones>] [--brightness <0-100>] \
         [--bank <id|index>] [--slot <1-16>] [--library-only] [--preview]",
        "a recipe id (see 'soundboard recipes')",
    )?;
    if library_only && (bank.is_some() || slot.is_some()) {
        return Err(
            "'--library-only' puts the sound on no pad: leave out '--bank' and '--slot'.".into(),
        );
    }
    if preview && (library_only || bank.is_some() || slot.is_some()) {
        return Err(
            "'--preview' only plays the sound and stores nothing: leave out '--bank', '--slot' \
             and '--library-only'."
                .into(),
        );
    }
    Ok(SoundboardCommand::Generate {
        recipe,
        params,
        bank,
        slot,
        library_only,
        preview,
    })
}

/// A number within `lo..=hi` for `flag`.
fn parse_range(raw: &str, flag: &str, lo: f32, hi: f32) -> Result<f32, String> {
    raw.trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && (lo..=hi).contains(v))
        .ok_or_else(|| format!("'{raw}' is not a number from {lo} to {hi} for '{flag}'."))
}

/// The recipes as text.
pub fn format_recipes(recipes: &[SoundboardRecipe]) -> String {
    let mut out = String::new();
    for r in recipes {
        out.push_str(&format!(
            "{:<15} {} ({}-{} ms, default {} ms; brightness {})\n",
            r.id,
            r.description,
            r.min_length_ms,
            r.max_length_ms,
            r.default_length_ms,
            r.brightness_does
        ));
    }
    out.push_str(&format!(
        "{} recipes. Pitch -12 to 12 semitones (0 = the recipe's own), brightness 0 to 100 (50 = \
         the recipe's own).\n",
        recipes.len()
    ));
    out
}

fn parse_clip_info<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let mut info = SoundboardClipInfoPatch::default();
    let mut pos = Vec::new();
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if take_info_flag(&token, &mut args, &mut info)? {
        } else if token.starts_with("--") {
            return Err(unknown_option(&token, "clip-info"));
        } else {
            pos.push(token);
        }
    }
    if globals.help || globals.version {
        return Ok(SoundboardCommand::Help);
    }
    let sha256 = one_positional(
        pos,
        "clip-info",
        "clip-info <sha256> [--license <text>] [--author <text>] [--source-url <url>] [--tags <a,b,c>]",
        "the clip's sha256 (see 'soundboard library')",
    )?;
    if info == SoundboardClipInfoPatch::default() {
        return Err(
            "'soundboard clip-info' needs at least one of --license, --author, --source-url or --tags."
                .into(),
        );
    }
    Ok(SoundboardCommand::ClipInfo { sha256, info })
}

fn parse_credits<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<SoundboardCommand, String> {
    let mut bank = None;
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        if let Some(v) = take_flag_value(&token, "--bank", &mut args, "a bank id or number")? {
            bank = Some(v);
        } else if token.starts_with("--") {
            return Err(unknown_option(&token, "credits"));
        } else {
            return Err(format!(
                "'soundboard credits' takes no positional arguments, but got '{token}'."
            ));
        }
    }
    Ok(SoundboardCommand::Credits { bank })
}

fn parse_db(raw: &str, flag: &str) -> Result<f32, String> {
    let trimmed = raw.trim();
    let v: f32 = trimmed
        .parse()
        .map_err(|_| format!("'{raw}' is not a valid dB number for '{flag}'."))?;
    if !v.is_finite() {
        return Err(format!("'{raw}' is not a usable dB number for '{flag}'."));
    }
    Ok(v)
}

/// Runs a `soundboard` command against an open [`Client`].
pub fn run_soundboard(
    cmd: SoundboardCommand,
    client: &mut Client,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    match cmd {
        SoundboardCommand::Help => {
            write!(out, "{SOUNDBOARD_HELP}")?;
            Ok(())
        }
        SoundboardCommand::List { bank } => run_list(bank.as_deref(), client, json, out),
        SoundboardCommand::Play {
            target,
            bank,
            cue_only,
        } => run_play(&target, bank.as_deref(), cue_only, client, json, out),
        SoundboardCommand::Stop {
            target,
            bank,
            fade_ms,
        } => run_stop(&target, bank.as_deref(), fade_ms, client, json, out),
        SoundboardCommand::StopAll { fade_ms } => {
            match client.call(&Request::SoundboardStopAll {
                fade_ms,
                by: StudioCaller::User,
            })? {
                Response::SoundboardStatus { status } => {
                    if json {
                        json_line(out, &status)
                    } else {
                        let fade = fade_ms
                            .map(|ms| format!(" (fade {ms} ms)"))
                            .unwrap_or_default();
                        writeln!(out, "Stopped all soundboard pads{fade}.")
                    }
                }
                other => unexpected(other),
            }
        }
        SoundboardCommand::Level {
            gain_db,
            mute,
            duck,
            cue_only,
            send_to_virtual_source,
        } => {
            let req = if gain_db.is_none()
                && mute.is_none()
                && duck.is_none()
                && cue_only.is_none()
                && send_to_virtual_source.is_none()
            {
                Request::SoundboardStatus
            } else {
                Request::SoundboardSetLevel {
                    gain_db,
                    mute,
                    duck,
                    cue_only,
                    send_to_virtual_source,
                }
            };
            match client.call(&req)? {
                Response::SoundboardStatus { status } => {
                    if json {
                        json_line(out, &status)
                    } else {
                        write!(out, "{}", format_soundboard_status(&status))
                    }
                }
                other => unexpected(other),
            }
        }
        SoundboardCommand::Import {
            path,
            bank,
            new_banks,
            link_only,
            max_files,
            info,
        } => run_import(
            &path,
            bank.as_deref(),
            new_banks,
            link_only,
            max_files,
            info,
            client,
            json,
            out,
        ),
        SoundboardCommand::ExportBank { bank, folder } => {
            let (banks, _) = fetch_list(client, None)?;
            let bank_id = resolve_bank_in_list(&banks, &bank)?.id.clone();
            match client.call(&Request::SoundboardExportBank {
                bank_id,
                folder: absolute_path(&folder)?,
                by: StudioCaller::User,
            })? {
                Response::SoundboardBankExport { export } => {
                    if json {
                        json_line(out, &export)
                    } else {
                        writeln!(
                            out,
                            "Exported bank '{}' to {}: {} pad(s), {} sound file(s).",
                            export.bank_id,
                            export.folder.display(),
                            export.pads,
                            export.clips
                        )?;
                        for note in &export.skipped {
                            writeln!(out, "  left out: {note}")?;
                        }
                        Ok(())
                    }
                }
                other => unexpected(other),
            }
        }
        SoundboardCommand::ImportBank { folder } => {
            match client.call(&Request::SoundboardImportBank {
                folder: absolute_path(&folder)?,
                by: StudioCaller::User,
            })? {
                Response::SoundboardImportReport { report } => print_report(&report, json, out),
                other => unexpected(other),
            }
        }
        SoundboardCommand::Library { query, tag } => {
            match client.call(&Request::SoundboardLibraryList { query, tag })? {
                Response::SoundboardLibrary { clips } => {
                    if json {
                        json_line(out, &clips)
                    } else {
                        write!(out, "{}", format_library(&clips))
                    }
                }
                other => unexpected(other),
            }
        }
        SoundboardCommand::Put { sha256, bank, slot } => {
            let bank_id = match bank {
                Some(sel) => {
                    let (banks, _) = fetch_list(client, None)?;
                    Some(resolve_bank_in_list(&banks, &sel)?.id.clone())
                }
                None => None,
            };
            match client.call(&Request::SoundboardPutLibraryClip {
                sha256: sha256.trim().to_ascii_lowercase(),
                bank_id,
                slot: slot.map(|s| s - 1),
                by: StudioCaller::User,
            })? {
                Response::SoundboardPad { bank_id, pad } => {
                    if json {
                        json_line(out, &pad)
                    } else {
                        writeln!(
                            out,
                            "Put '{}' on slot {} of bank '{bank_id}'.",
                            pad.label,
                            pad.slot.map_or(0, |s| u32::from(s) + 1)
                        )
                    }
                }
                other => unexpected(other),
            }
        }
        SoundboardCommand::Recipes => match client.call(&Request::SoundboardRecipes)? {
            Response::SoundboardRecipes { recipes } => {
                if json {
                    json_line(out, &recipes)
                } else {
                    write!(out, "{}", format_recipes(&recipes))
                }
            }
            other => unexpected(other),
        },
        SoundboardCommand::Generate {
            recipe,
            params,
            preview: true,
            ..
        } => match client.call(&Request::SoundboardPreviewSound { recipe, params })? {
            Response::SoundboardPreview { duration_ms } => {
                if json {
                    json_line(out, &serde_json::json!({ "preview_ms": duration_ms }))
                } else {
                    writeln!(
                        out,
                        "Playing a {duration_ms} ms preview in the headphones. Nothing was stored."
                    )
                }
            }
            other => unexpected(other),
        },
        SoundboardCommand::Generate {
            recipe,
            params,
            bank,
            slot,
            library_only,
            preview: false,
        } => {
            let bank_id = match bank {
                Some(sel) => {
                    let (banks, _) = fetch_list(client, None)?;
                    Some(resolve_bank_in_list(&banks, &sel)?.id.clone())
                }
                None => None,
            };
            match client.call(&Request::SoundboardGenerateSound {
                recipe,
                params,
                bank_id,
                slot: slot.map(|s| s - 1),
                library_only,
                by: StudioCaller::User,
            })? {
                Response::SoundboardGenerated {
                    sound,
                    bank_id,
                    pad,
                } => {
                    if json {
                        json_line(
                            out,
                            &serde_json::json!({ "sound": sound, "bank_id": bank_id, "pad": pad }),
                        )
                    } else {
                        match (pad, bank_id) {
                            (Some(pad), Some(bank_id)) => writeln!(
                                out,
                                "Made '{}' ({} ms) and put it on slot {} of bank '{bank_id}'. \
                                 sha256 {}",
                                sound.title,
                                sound.duration_ms,
                                pad.slot.map_or(0, |s| u32::from(s) + 1),
                                sound.sha256
                            ),
                            _ => writeln!(
                                out,
                                "Made '{}' ({} ms) and added it to the library. sha256 {}",
                                sound.title, sound.duration_ms, sound.sha256
                            ),
                        }
                    }
                }
                other => unexpected(other),
            }
        }
        SoundboardCommand::ClipInfo { sha256, info } => {
            match client.call(&Request::SoundboardSetClipInfo {
                sha256,
                info,
                by: StudioCaller::User,
            })? {
                Response::SoundboardLibrary { clips } => {
                    if json {
                        json_line(out, &clips)
                    } else {
                        write!(out, "Updated the clip info.\n{}", format_library(&clips))
                    }
                }
                other => unexpected(other),
            }
        }
        SoundboardCommand::Credits { bank } => {
            let bank_id = match bank {
                Some(sel) => {
                    let (banks, _) = fetch_list(client, None)?;
                    Some(resolve_bank_in_list(&banks, &sel)?.id.clone())
                }
                None => None,
            };
            match client.call(&Request::SoundboardCredits { bank_id })? {
                Response::SoundboardCredits { credits } => {
                    if json {
                        json_line(out, &credits)
                    } else if credits.text.is_empty() {
                        writeln!(
                            out,
                            "No sound on the board needs credit ({} need none, {} have no license info).",
                            credits.no_credit_needed, credits.unknown_license
                        )
                    } else {
                        write!(out, "{}", credits.text)?;
                        if credits.unknown_license > 0 {
                            eprintln!(
                                "Note: {} sound(s) have no license info and are not listed.",
                                credits.unknown_license
                            );
                        }
                        Ok(())
                    }
                }
                other => unexpected(other),
            }
        }
        SoundboardCommand::Bank { target } => run_bank(target.as_ref(), client, json, out),
        SoundboardCommand::Retry => match client.call(&Request::SoundboardRetry)? {
            Response::SoundboardStatus { status } => {
                if json {
                    json_line(out, &status)
                } else if status.available {
                    writeln!(out, "The soundboard is on again.")
                } else {
                    writeln!(
                        out,
                        "The soundboard is still off: {}",
                        status.reason.as_deref().unwrap_or("the cause is not fixed")
                    )
                }
            }
            other => unexpected(other),
        },
    }
}

#[derive(Serialize)]
struct SoundboardListJson<'a> {
    banks: &'a [SoundboardBank],
    status: &'a SoundboardStatus,
}

/// Makes `raw` absolute against the current folder (the service needs absolute paths).
fn absolute_path(raw: &str) -> io::Result<std::path::PathBuf> {
    std::path::absolute(raw)
}

#[allow(clippy::too_many_arguments)]
fn run_import(
    path: &str,
    bank: Option<&str>,
    new_banks: bool,
    link_only: bool,
    max_files: Option<u32>,
    info: SoundboardClipInfoPatch,
    client: &mut Client,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let abs = absolute_path(path)?;
    let meta = std::fs::metadata(&abs)
        .map_err(|e| io::Error::other(format!("Could not read '{path}': {e}")))?;
    let has_info = info != SoundboardClipInfoPatch::default();
    let (banks, status) = fetch_list(client, None)?;
    if meta.is_dir() {
        let bank_id = match bank {
            Some(sel) => Some(resolve_bank_in_list(&banks, sel)?.id.clone()),
            None => None,
        };
        let report = match client.call(&Request::SoundboardImportFolder {
            folder: abs,
            bank_id,
            new_banks,
            link_only,
            max_files,
            info: has_info.then_some(info),
            by: StudioCaller::User,
        })? {
            Response::SoundboardImportReport { report } => report,
            other => return unexpected(other),
        };
        return print_report(&report, json, out);
    }

    // One file: it goes on the first free slot of the chosen bank.
    let target = pick_bank(&banks, &status, bank)?;
    let Some(slot) = (0..16u8).find(|s| !target.pads.iter().any(|p| p.slot == Some(*s))) else {
        return Err(io::Error::other(format!(
            "Soundboard bank '{}' is full. Pick another bank with --bank, or import a folder with --new-banks.",
            target.id
        )));
    };
    if target.pads.len() >= 16 {
        return Err(io::Error::other(format!(
            "Soundboard bank '{}' is full.",
            target.id
        )));
    }
    let bank_id = target.id.clone();
    let pad = match client.call(&Request::SoundboardImportClip {
        bank_id: bank_id.clone(),
        source_path: abs,
        pad_id: None,
        slot: Some(slot),
        label: None,
        link_only,
        normalize: None,
        by: StudioCaller::User,
    })? {
        Response::SoundboardPad { pad, .. } => pad,
        other => return unexpected(other),
    };
    if has_info && let Some(sha256) = pad.clip.sha256.clone() {
        match client.call(&Request::SoundboardSetClipInfo {
            sha256,
            info,
            by: StudioCaller::User,
        })? {
            Response::SoundboardLibrary { .. } => {}
            other => return unexpected(other),
        }
    }
    if json {
        json_line(out, &pad)
    } else {
        writeln!(
            out,
            "Added '{}' to slot {} of bank '{bank_id}'.",
            pad.label,
            slot + 1
        )
    }
}

fn print_report(
    report: &SoundboardImportReport,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    if json {
        json_line(out, report)
    } else {
        write!(out, "{}", format_import_report(report))
    }
}

fn skip_reason_text(reason: SoundboardSkipReason) -> &'static str {
    match reason {
        SoundboardSkipReason::Duplicate => "the same sound is already in this import",
        SoundboardSkipReason::AlreadyOnBoard => "already on a pad",
        SoundboardSkipReason::NoRoom => "no free pad",
        SoundboardSkipReason::TooLarge => "too large",
        SoundboardSkipReason::Unreadable => "could not be read as audio",
        SoundboardSkipReason::ChecksumMismatch => "does not match its checksum",
    }
}

/// "Added x of y" and one line per file that was left out, with the reason.
pub fn format_import_report(r: &SoundboardImportReport) -> String {
    let mut text = format!("Added {} of {} sound(s).\n", r.added, r.found);
    for id in &r.banks_created {
        text.push_str(&format!("  made new bank '{id}'\n"));
    }
    if !r.routed_to_virtual_source.is_empty() {
        text.push_str(&format!(
            "  {} pad(s) send to the Norse Voice Mix source: {}\n",
            r.routed_to_virtual_source.len(),
            r.routed_to_virtual_source.join(", ")
        ));
    }
    for s in &r.skipped {
        text.push_str(&format!(
            "  skipped {}: {}",
            s.name,
            skip_reason_text(s.reason)
        ));
        if let Some(d) = &s.detail {
            text.push_str(&format!(" ({d})"));
        }
        text.push('\n');
    }
    if r.over_limit > 0 {
        text.push_str(&format!(
            "  {} more audio file(s) were over the 256-file limit and were not looked at.\n",
            r.over_limit
        ));
    }
    if r.ignored_non_audio > 0 {
        text.push_str(&format!(
            "  {} file(s) were not audio and were ignored.\n",
            r.ignored_non_audio
        ));
    }
    if r.skipped
        .iter()
        .any(|s| s.reason == SoundboardSkipReason::NoRoom)
    {
        text.push_str("  The bank is full: use --new-banks to add banks for the rest.\n");
    }
    text
}

/// One line per library clip: short checksum, title, license, tags, and where it is used.
pub fn format_library(clips: &[SoundboardLibraryClip]) -> String {
    if clips.is_empty() {
        return "No clips in the library.\n".to_owned();
    }
    let mut text = String::new();
    for c in clips {
        let sha = c.sha256.as_deref().map_or("-", |s| &s[..s.len().min(12)]);
        text.push_str(&format!("{sha}  {}", c.title));
        if let Some(l) = &c.info.license {
            text.push_str(&format!("  [{l}]"));
        }
        if let Some(a) = &c.info.author {
            text.push_str(&format!("  by {a}"));
        }
        if !c.info.tags.is_empty() {
            text.push_str(&format!("  #{}", c.info.tags.join(" #")));
        }
        if c.used_by.is_empty() {
            text.push_str("  (not on a pad)");
        } else {
            text.push_str(&format!("  ({} pad(s))", c.used_by.len()));
        }
        if !c.present {
            text.push_str("  MISSING FILE");
        }
        text.push('\n');
    }
    text
}

fn fetch_list(
    client: &mut Client,
    bank_id: Option<String>,
) -> io::Result<(Vec<SoundboardBank>, SoundboardStatus)> {
    match client.call(&Request::SoundboardList { bank_id })? {
        Response::SoundboardList { banks, status } => Ok((banks, status)),
        other => unexpected(other),
    }
}

fn run_list(
    bank: Option<&str>,
    client: &mut Client,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let (banks, status) = match bank {
        None => fetch_list(client, None)?,
        Some(sel) if is_numeric_selector(sel) => {
            let (all_banks, status) = fetch_list(client, None)?;
            let matched = resolve_bank_in_list(&all_banks, sel)?.clone();
            (vec![matched], status)
        }
        Some(id) => fetch_list(client, Some(id.to_owned()))?,
    };
    if json {
        json_line(
            out,
            &SoundboardListJson {
                banks: &banks,
                status: &status,
            },
        )
    } else {
        write!(out, "{}", format_soundboard_list(&banks, &status))
    }
}

fn run_play(
    target: &str,
    bank: Option<&str>,
    cue_only: bool,
    client: &mut Client,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let (bank_id, pad_id) = resolve_play_target(target, bank, client)?;
    match client.call(&Request::SoundboardPlay {
        bank_id: bank_id.clone(),
        pad_id: pad_id.clone(),
        cue_only,
        by: StudioCaller::User,
    })? {
        Response::SoundboardStatus { status } => {
            if json {
                json_line(out, &status)
            } else if let Some(active) = status.active_pads.iter().find(|p| p.pad_id == pad_id) {
                let cue = if active.cue_only { " (cue only)" } else { "" };
                writeln!(
                    out,
                    "Playing '{}' ({}) from bank '{}'{cue}.",
                    active.label, active.pad_id, active.bank_id
                )
            } else {
                writeln!(
                    out,
                    "Triggered '{pad_id}' (active pads: {}).",
                    status.active_pads.len()
                )
            }
        }
        other => unexpected(other),
    }
}

fn run_stop(
    target: &str,
    bank: Option<&str>,
    fade_ms: Option<u64>,
    client: &mut Client,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let pad_id = resolve_stop_target(target, bank, client)?;
    match client.call(&Request::SoundboardStop {
        pad_id: pad_id.clone(),
        fade_ms,
        by: StudioCaller::User,
    })? {
        Response::SoundboardStatus { status } => {
            if json {
                json_line(out, &status)
            } else {
                let fade = fade_ms
                    .map(|ms| format!(" (fade {ms} ms)"))
                    .unwrap_or_default();
                writeln!(
                    out,
                    "Stopped '{pad_id}'{fade} (active pads: {}).",
                    status.active_pads.len()
                )
            }
        }
        other => unexpected(other),
    }
}

#[derive(Serialize)]
struct SoundboardBanksJson<'a> {
    active_bank_id: Option<&'a str>,
    banks: &'a [SoundboardBank],
}

#[derive(Serialize)]
struct SoundboardBankJson<'a> {
    active_bank_id: &'a str,
    bank: &'a SoundboardBank,
}

fn run_bank(
    target: Option<&BankTarget>,
    client: &mut Client,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let (banks, status) = fetch_list(client, None)?;
    let Some(target) = target else {
        if json {
            return json_line(
                out,
                &SoundboardBanksJson {
                    active_bank_id: status.active_bank_id.as_deref(),
                    banks: &banks,
                },
            );
        }
        return write!(out, "{}", format_soundboard_banks(&banks, &status));
    };

    let resolved = resolve_bank_target(&banks, &status, target)?;
    if status.active_bank_id.as_deref() == Some(resolved.id.as_str()) {
        if json {
            return json_line(
                out,
                &SoundboardBankJson {
                    active_bank_id: &resolved.id,
                    bank: resolved,
                },
            );
        }
        return writeln!(
            out,
            "Active soundboard bank: {} ({}, bank {}).",
            resolved.name,
            resolved.id,
            resolved.index + 1
        );
    }

    match client.call(&Request::SoundboardSelectBank {
        bank_id: resolved.id.clone(),
    })? {
        Response::SoundboardStatus { status } => {
            let active_id = status
                .active_bank_id
                .as_deref()
                .unwrap_or(resolved.id.as_str());
            if json {
                return json_line(
                    out,
                    &SoundboardBankJson {
                        active_bank_id: active_id,
                        bank: resolved,
                    },
                );
            }
            writeln!(
                out,
                "Active soundboard bank: {} ({}, bank {}).",
                resolved.name,
                active_id,
                resolved.index + 1
            )
        }
        other => unexpected(other),
    }
}

fn is_numeric_selector(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && t.chars().all(|c| c.is_ascii_digit())
}

fn resolve_play_target(
    target: &str,
    bank: Option<&str>,
    client: &mut Client,
) -> io::Result<(Option<String>, String)> {
    let need_lookup = is_numeric_selector(target) || bank.is_some_and(is_numeric_selector);
    if !need_lookup {
        return Ok((bank.map(str::to_owned), target.to_owned()));
    }
    let (banks, status) = fetch_list(client, None)?;
    let chosen_bank = pick_bank(&banks, &status, bank)?;
    let pad = resolve_pad_in_bank(chosen_bank, target)?;
    Ok((Some(chosen_bank.id.clone()), pad.id.clone()))
}

fn resolve_stop_target(
    target: &str,
    bank: Option<&str>,
    client: &mut Client,
) -> io::Result<String> {
    let need_lookup = is_numeric_selector(target) || bank.is_some();
    if !need_lookup {
        return Ok(target.to_owned());
    }
    let (banks, status) = fetch_list(client, None)?;
    let chosen_bank = pick_bank(&banks, &status, bank)?;
    let pad = resolve_pad_in_bank(chosen_bank, target)?;
    Ok(pad.id.clone())
}

fn pick_bank<'a>(
    banks: &'a [SoundboardBank],
    status: &SoundboardStatus,
    explicit: Option<&str>,
) -> io::Result<&'a SoundboardBank> {
    if let Some(sel) = explicit {
        return resolve_bank_in_list(banks, sel);
    }
    if let Some(active_id) = status.active_bank_id.as_deref()
        && let Some(b) = banks.iter().find(|b| b.id == active_id)
    {
        return Ok(b);
    }
    banks
        .first()
        .ok_or_else(|| io::Error::other("No soundboard bank is available."))
}

fn resolve_bank_in_list<'a>(
    banks: &'a [SoundboardBank],
    selector: &str,
) -> io::Result<&'a SoundboardBank> {
    let trimmed = selector.trim();
    if is_numeric_selector(trimmed) {
        if let Ok(n) = trimmed.parse::<u8>()
            && (1..=8).contains(&n)
            && let Some(b) = banks.iter().find(|b| b.index == n - 1)
        {
            return Ok(b);
        }
        if let Some(b) = banks.iter().find(|b| b.id == trimmed) {
            return Ok(b);
        }
        return Err(io::Error::other(format!(
            "Soundboard bank '{selector}' was not found (use bank 1..=8 or a bank id)."
        )));
    }
    banks
        .iter()
        .find(|b| b.id == trimmed)
        .ok_or_else(|| io::Error::other(format!("Soundboard bank '{selector}' was not found.")))
}

fn resolve_pad_in_bank<'a>(
    bank: &'a SoundboardBank,
    target: &str,
) -> io::Result<&'a SoundboardPad> {
    let trimmed = target.trim();
    if is_numeric_selector(trimmed) {
        if let Ok(n) = trimmed.parse::<u8>()
            && (1..=16).contains(&n)
        {
            if let Some(p) = bank.pads.iter().find(|p| p.slot == Some(n - 1)) {
                return Ok(p);
            }
            if let Some(p) = bank.pads.iter().find(|p| p.id == trimmed) {
                return Ok(p);
            }
            return Err(io::Error::other(format!(
                "No pad in slot {n} of soundboard bank '{}'.",
                bank.id
            )));
        }
        if let Some(p) = bank.pads.iter().find(|p| p.id == trimmed) {
            return Ok(p);
        }
        return Err(io::Error::other(format!(
            "Pad slot '{target}' is out of range (use 1..=16 or a pad id)."
        )));
    }

    bank.pads.iter().find(|p| p.id == trimmed).ok_or_else(|| {
        io::Error::other(format!(
            "Pad '{target}' was not found in soundboard bank '{}'.",
            bank.id
        ))
    })
}

fn resolve_bank_target<'a>(
    banks: &'a [SoundboardBank],
    status: &SoundboardStatus,
    target: &BankTarget,
) -> io::Result<&'a SoundboardBank> {
    if banks.is_empty() {
        return Err(io::Error::other("No soundboard banks are available."));
    }
    let current_pos = status
        .active_bank_id
        .as_deref()
        .and_then(|id| banks.iter().position(|b| b.id == id))
        .unwrap_or(0);
    match target {
        BankTarget::Next => Ok(&banks[(current_pos + 1) % banks.len()]),
        BankTarget::Prev => Ok(&banks[(current_pos + banks.len() - 1) % banks.len()]),
        BankTarget::Number(n) => banks
            .iter()
            .find(|b| b.index == n - 1)
            .ok_or_else(|| io::Error::other(format!("Soundboard bank {n} was not found."))),
        BankTarget::Id(id) => banks
            .iter()
            .find(|b| b.id == *id)
            .ok_or_else(|| io::Error::other(format!("Soundboard bank '{id}' was not found."))),
    }
}

/// Formats [`SoundboardStatus`] for people.
pub fn format_soundboard_status(s: &SoundboardStatus) -> String {
    let mut out = format!(
        "Soundboard: {}, {}, {}, {}, {}",
        format_db(s.gain_db),
        if s.mute { "muted" } else { "unmuted" },
        if s.duck { "ducking on" } else { "ducking off" },
        if s.cue_only {
            "cue-only on"
        } else {
            "cue-only off"
        },
        if s.send_to_virtual_source {
            "virtual-source on"
        } else if s.virtual_source_active {
            "virtual-source active (send off)"
        } else {
            "virtual-source off"
        }
    );
    if s.allow_agent_soundboard {
        out.push_str(", assistant allowed");
    }
    if s.lease_active {
        out.push_str(", engine active");
    }
    if s.recording_soundboard {
        out.push_str(", recording Soundboard.wav");
    }
    if !s.available {
        let why = s.reason.as_deref().unwrap_or("disabled");
        out.push_str(&format!(" [UNAVAILABLE: {why}]"));
    }
    out.push('\n');

    if let Some(bank) = &s.active_bank_id {
        out.push_str(&format!("  Active bank: {bank}\n"));
    }
    if !s.active_pads.is_empty() {
        let names: Vec<String> = s
            .active_pads
            .iter()
            .map(|p| {
                if p.cue_only {
                    format!("{} [cue]", p.pad_id)
                } else {
                    p.pad_id.clone()
                }
            })
            .collect();
        out.push_str(&format!("  Playing: {}\n", names.join(", ")));
    }
    out
}

/// Formats soundboard banks and pads for people (`soundboard list`).
pub fn format_soundboard_list(banks: &[SoundboardBank], status: &SoundboardStatus) -> String {
    let mut out = format_soundboard_status(status);
    if banks.is_empty() {
        out.push_str("No soundboard banks found.\n");
        return out;
    }

    for bank in banks {
        let active = if status.active_bank_id.as_deref() == Some(bank.id.as_str()) {
            " [active]"
        } else {
            ""
        };
        out.push_str(&format!(
            "Bank {}: {} ({}){active}\n",
            bank.index + 1,
            bank.name,
            bank.id
        ));
        if bank.pads.is_empty() {
            out.push_str("  (no pads)\n");
            continue;
        }
        for pad in &bank.pads {
            out.push_str(&format!("  {}\n", format_pad_line(pad)));
        }
    }
    out
}

/// Formats soundboard bank list for `soundboard bank`.
pub fn format_soundboard_banks(banks: &[SoundboardBank], status: &SoundboardStatus) -> String {
    if banks.is_empty() {
        return "No soundboard banks found.\n".into();
    }
    let effective_active = status
        .active_bank_id
        .as_deref()
        .or_else(|| banks.first().map(|b| b.id.as_str()));
    let mut out = String::new();
    for bank in banks {
        let marker = if effective_active == Some(bank.id.as_str()) {
            "*"
        } else {
            " "
        };
        let count = bank.pads.len();
        out.push_str(&format!(
            "{marker} Bank {}: {} ({}, {count} {})\n",
            bank.index + 1,
            bank.name,
            bank.id,
            if count == 1 { "pad" } else { "pads" }
        ));
    }
    out
}

fn format_pad_line(pad: &SoundboardPad) -> String {
    let slot = pad
        .slot
        .map(|s| format!("slot {:<2}", s + 1))
        .unwrap_or_else(|| "slot - ".into());
    let mode = word(&pad.mode);
    let mut tags = vec![mode];
    if pad.playing {
        tags.push("PLAYING".into());
    }
    if pad.cue_only {
        tags.push("cue-only".into());
    }
    if !pad.send_to_virtual_source {
        tags.push("no-virtual".into());
    }

    let loudness = match &pad.loudness {
        Some(l) => {
            let level = match l.basis {
                SoundboardLoudnessBasis::Silence => "silence".into(),
                _ => l
                    .integrated_lufs
                    .or(l.max_momentary_lufs)
                    .map(|v| format!("{v:.1} LUFS"))
                    .unwrap_or_else(|| format!("target {:.1} LUFS", l.target_lufs)),
            };
            let norm = if pad.normalize {
                format!("auto {:+.1} dB", l.computed_gain_db)
            } else {
                "norm off".into()
            };
            format!("{level}, {norm}")
        }
        None => {
            if pad.normalize {
                "unmeasured".into()
            } else {
                "norm off".into()
            }
        }
    };

    let mut line = format!(
        "{slot}  {}  \"{}\"  [{}]  {loudness}, gain {:+.1} dB",
        pad.id,
        pad.label,
        tags.join(", "),
        pad.gain_db
    );
    if let Some(reason) = &pad.unavailable_reason {
        line.push_str(&format!("  [UNAVAILABLE: {reason}]"));
    }
    line
}

/// Formats a Soundboard [`Event`] for `norse-voice-ctl watch`.
pub fn format_soundboard_event(event: &Event) -> Option<String> {
    let text = match event {
        Event::SoundboardChanged { banks, status } => {
            let pad_count: usize = banks.iter().map(|b| b.pads.len()).sum();
            format!(
                "Soundboard changed: {} {}, {} {}, {} active",
                banks.len(),
                if banks.len() == 1 { "bank" } else { "banks" },
                pad_count,
                if pad_count == 1 { "pad" } else { "pads" },
                status.active_pads.len()
            )
        }
        Event::SoundboardState { status } => {
            let mut flags = vec![format_db(status.gain_db)];
            if status.mute {
                flags.push("muted".into());
            }
            if status.duck {
                flags.push("ducking".into());
            }
            if status.cue_only {
                flags.push("cue-only".into());
            }
            if status.send_to_virtual_source {
                flags.push("virtual-source".into());
            }
            if !status.available {
                let why = status.reason.as_deref().unwrap_or("disabled");
                return Some(format!("Soundboard: unavailable ({why})"));
            }
            if status.active_pads.is_empty() {
                format!("Soundboard: idle ({})", flags.join(", "))
            } else {
                let pads: Vec<&str> = status
                    .active_pads
                    .iter()
                    .map(|p| p.pad_id.as_str())
                    .collect();
                format!(
                    "Soundboard: playing {} ({})",
                    pads.join(", "),
                    flags.join(", ")
                )
            }
        }
        Event::SoundboardPadFinished {
            bank_id, pad_id, ..
        } => {
            format!("Soundboard pad finished: {bank_id}/{pad_id}")
        }
        _ => return None,
    };
    Some(text)
}

fn format_db(db: f32) -> String {
    let clean = if db == 0.0 { 0.0 } else { db };
    format!("{clean:+.1} dB")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Command, parse_args};
    use nv_ipc::{
        LoopbackResult, LoopbackState, SoundboardActivePad, SoundboardClipRef,
        SoundboardClipStorage, SoundboardLoudness, SoundboardPadTint, SoundboardPlayMode, VERSION,
        recv, send,
    };
    use std::io::{BufReader, BufWriter};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::thread;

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
            let dir = std::env::temp_dir().join(format!("nv-cli-sb-{}-{n}", std::process::id()));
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
        F: FnMut(Request) -> Response + Send + 'static,
    {
        let temp = TempSock::new();
        let listener = UnixListener::bind(&temp.sock).unwrap();
        let mut handler = handler;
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
        let mut client = Client::connect_to(&temp.sock, "cli").unwrap();
        f(&mut client);
        drop(client);
        handle.join().unwrap();
    }

    fn sample_pad(
        id: &str,
        label: &str,
        slot: Option<u8>,
        mode: SoundboardPlayMode,
    ) -> SoundboardPad {
        SoundboardPad {
            id: id.into(),
            label: label.into(),
            slot,
            tint: Some(SoundboardPadTint::Accent),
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
                path: format!("{id}.wav"),
                storage: SoundboardClipStorage::Copied,
                original_name: Some(format!("{id}.wav")),
                sha256: None,
                duration_ms: Some(1200),
            },
            loudness: Some(SoundboardLoudness {
                duration_ms: 1200,
                integrated_lufs: Some(-21.5),
                max_momentary_lufs: Some(-19.0),
                true_peak_dbtp: Some(-4.0),
                basis: SoundboardLoudnessBasis::Integrated,
                target_lufs: -18.0,
                ceiling_dbtp: -1.0,
                computed_gain_db: 3.5,
                gain_capped: false,
                ceiling_limited: false,
            }),
            playing: false,
            waveform: Vec::new(),
            voice_fx: None,
            unavailable_reason: None,
        }
    }

    fn sample_banks() -> Vec<SoundboardBank> {
        let mut broken = sample_pad(
            "broken-pad",
            "Broken Pad",
            Some(1),
            SoundboardPlayMode::Loop,
        );
        broken.unavailable_reason = Some("missing audio file".into());
        vec![
            SoundboardBank {
                id: "default".into(),
                name: "Default".into(),
                index: 0,
                pads: vec![
                    sample_pad(
                        "test-tone",
                        "Test tone",
                        Some(0),
                        SoundboardPlayMode::OneShot,
                    ),
                    broken,
                ],
            },
            SoundboardBank {
                id: "sfx".into(),
                name: "Sound FX".into(),
                index: 1,
                pads: vec![sample_pad(
                    "airhorn",
                    "Airhorn",
                    Some(2),
                    SoundboardPlayMode::Toggle,
                )],
            },
        ]
    }

    fn sample_status(active_bank_id: Option<&str>) -> SoundboardStatus {
        SoundboardStatus {
            gain_db: -3.0,
            mute: false,
            duck: true,
            cue_only: false,
            send_to_virtual_source: false,
            virtual_source_active: false,
            allow_agent_soundboard: false,
            surface_open: false,
            lease_active: true,
            recording_soundboard: false,
            available: true,
            reason: None,
            active_bank_id: active_bank_id.map(str::to_owned),
            active_pads: vec![],
        }
    }

    #[test]
    fn parses_all_soundboard_subcommands_and_global_flags() {
        assert_eq!(
            parse_args(s(&["soundboard"])).unwrap().command,
            Command::Soundboard(SoundboardCommand::Help)
        );
        assert_eq!(
            parse_args(s(&["soundboard", "help"])).unwrap().command,
            Command::Soundboard(SoundboardCommand::Help)
        );
        assert_eq!(
            parse_args(s(&["soundboard", "--help"])).unwrap().command,
            Command::Soundboard(SoundboardCommand::Help)
        );
        assert_eq!(
            parse_args(s(&["soundboard", "play", "--help"]))
                .unwrap()
                .command,
            Command::Soundboard(SoundboardCommand::Help)
        );
        assert_eq!(
            parse_args(s(&["soundboard", "-V"])).unwrap().command,
            Command::Version
        );

        let cli = parse_args(s(&["--json", "soundboard", "list", "--bank=2"])).unwrap();
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Soundboard(SoundboardCommand::List {
                bank: Some("2".into()),
            })
        );

        let cli = parse_args(s(&[
            "soundboard",
            "play",
            "1",
            "--bank",
            "sfx",
            "--cue",
            "--socket=/tmp/sb.sock",
        ]))
        .unwrap();
        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/sb.sock")));
        assert_eq!(
            cli.command,
            Command::Soundboard(SoundboardCommand::Play {
                target: "1".into(),
                bank: Some("sfx".into()),
                cue_only: true,
            })
        );

        assert_eq!(
            parse_args(s(&["soundboard", "stop", "airhorn", "--fade-ms", "250"]))
                .unwrap()
                .command,
            Command::Soundboard(SoundboardCommand::Stop {
                target: "airhorn".into(),
                bank: None,
                fade_ms: Some(250),
            })
        );

        assert_eq!(
            parse_args(s(&["soundboard", "stop-all", "--fade-ms=150"]))
                .unwrap()
                .command,
            Command::Soundboard(SoundboardCommand::StopAll { fade_ms: Some(150) })
        );

        assert_eq!(
            parse_args(s(&["soundboard", "level"])).unwrap().command,
            Command::Soundboard(SoundboardCommand::Level {
                gain_db: None,
                mute: None,
                duck: None,
                cue_only: None,
                send_to_virtual_source: None,
            })
        );

        assert_eq!(
            parse_args(s(&[
                "soundboard",
                "level",
                "--gain-db",
                "-6.5",
                "--mute",
                "on",
                "--duck=off",
                "--cue",
                "yes",
                "--virtual=0",
            ]))
            .unwrap()
            .command,
            Command::Soundboard(SoundboardCommand::Level {
                gain_db: Some(-6.5),
                mute: Some(true),
                duck: Some(false),
                cue_only: Some(true),
                send_to_virtual_source: Some(false),
            })
        );

        assert_eq!(
            parse_args(s(&["soundboard", "bank"])).unwrap().command,
            Command::Soundboard(SoundboardCommand::Bank { target: None })
        );
        assert_eq!(
            parse_args(s(&["soundboard", "bank", "next"]))
                .unwrap()
                .command,
            Command::Soundboard(SoundboardCommand::Bank {
                target: Some(BankTarget::Next),
            })
        );
        assert_eq!(
            parse_args(s(&["soundboard", "bank", "prev"]))
                .unwrap()
                .command,
            Command::Soundboard(SoundboardCommand::Bank {
                target: Some(BankTarget::Prev),
            })
        );
        assert_eq!(
            parse_args(s(&["soundboard", "bank", "3"])).unwrap().command,
            Command::Soundboard(SoundboardCommand::Bank {
                target: Some(BankTarget::Number(3)),
            })
        );
        assert_eq!(
            parse_args(s(&["soundboard", "bank", "sfx"]))
                .unwrap()
                .command,
            Command::Soundboard(SoundboardCommand::Bank {
                target: Some(BankTarget::Id("sfx".into())),
            })
        );
    }

    #[test]
    fn rejects_invalid_soundboard_commands_and_flags() {
        assert!(
            parse_args(s(&["soundboard", "bogus"]))
                .unwrap_err()
                .contains("Unknown soundboard command")
        );
        assert!(
            parse_args(s(&["soundboard", "list", "extra"]))
                .unwrap_err()
                .contains("takes no positional arguments")
        );
        assert!(
            parse_args(s(&["soundboard", "play"]))
                .unwrap_err()
                .contains("missing arguments")
        );
        assert!(
            parse_args(s(&["soundboard", "play", "1", "2"]))
                .unwrap_err()
                .contains("too many arguments")
        );
        assert!(
            parse_args(s(&["soundboard", "play", "1", "--fade-ms", "10"]))
                .unwrap_err()
                .contains("Unknown option")
        );
        assert!(
            parse_args(s(&["soundboard", "stop"]))
                .unwrap_err()
                .contains("missing arguments")
        );
        assert!(
            parse_args(s(&["soundboard", "stop", "1", "--fade-ms", "-5"]))
                .unwrap_err()
                .contains("valid millisecond")
        );
        assert!(
            parse_args(s(&["soundboard", "stop-all", "pad"]))
                .unwrap_err()
                .contains("takes no positional arguments")
        );
        assert!(
            parse_args(s(&["soundboard", "level", "--gain-db", "loud"]))
                .unwrap_err()
                .contains("valid dB number")
        );
        assert!(
            parse_args(s(&["soundboard", "level", "--gain-db", "NaN"]))
                .unwrap_err()
                .contains("usable dB number")
        );
        assert!(
            parse_args(s(&["soundboard", "level", "--mute", "maybe"]))
                .unwrap_err()
                .contains("Use on or off")
        );
        assert!(
            parse_args(s(&["soundboard", "level", "--virtual"]))
                .unwrap_err()
                .contains("needs 'on' or 'off'")
        );
        assert!(
            parse_args(s(&["soundboard", "bank", "0"]))
                .unwrap_err()
                .contains("1..=8")
        );
        assert!(
            parse_args(s(&["soundboard", "bank", "9"]))
                .unwrap_err()
                .contains("1..=8")
        );
        assert!(
            parse_args(s(&["soundboard", "bank", "1", "2"]))
                .unwrap_err()
                .contains("too many arguments")
        );
    }

    #[test]
    fn mock_daemon_drives_soundboard_list_play_stop_and_level() {
        run_with_mock(
            |req| match req {
                Request::SoundboardList { bank_id } => {
                    let banks = sample_banks();
                    let filtered = match bank_id {
                        Some(id) => banks.into_iter().filter(|b| b.id == id).collect(),
                        None => banks,
                    };
                    Response::SoundboardList {
                        banks: filtered,
                        status: sample_status(Some("default")),
                    }
                }
                Request::SoundboardPlay {
                    bank_id,
                    pad_id,
                    cue_only,
                    by,
                } => {
                    assert_eq!(by, StudioCaller::User);
                    let resolved_bank = bank_id.unwrap_or_else(|| "default".into());
                    let mut st = sample_status(Some(&resolved_bank));
                    st.active_pads.push(SoundboardActivePad {
                        bank_id: resolved_bank,
                        pad_id: pad_id.clone(),
                        label: if pad_id == "airhorn" {
                            "Airhorn".into()
                        } else {
                            "Test tone".into()
                        },
                        cue_only,
                        position_ms: 0,
                        duration_ms: Some(1200),
                        remaining_ms: Some(1200),
                        by,
                    });
                    Response::SoundboardStatus { status: st }
                }
                Request::SoundboardStop {
                    pad_id,
                    fade_ms,
                    by,
                } => {
                    assert_eq!(by, StudioCaller::User);
                    assert_eq!(pad_id, "test-tone");
                    assert_eq!(fade_ms, Some(200));
                    Response::SoundboardStatus {
                        status: sample_status(Some("default")),
                    }
                }
                Request::SoundboardStopAll { fade_ms, by } => {
                    assert_eq!(by, StudioCaller::User);
                    assert_eq!(fade_ms, Some(150));
                    Response::SoundboardStatus {
                        status: sample_status(Some("default")),
                    }
                }
                Request::SoundboardStatus => Response::SoundboardStatus {
                    status: sample_status(Some("default")),
                },
                Request::SoundboardSetLevel {
                    gain_db,
                    mute,
                    duck,
                    cue_only,
                    send_to_virtual_source,
                } => {
                    let mut st = sample_status(Some("default"));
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
                    if let Some(v) = send_to_virtual_source {
                        st.send_to_virtual_source = v;
                    }
                    Response::SoundboardStatus { status: st }
                }
                other => panic!("unexpected request: {other:?}"),
            },
            |client| {
                // 1. list (human & JSON)
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::List { bank: None },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let list_text = String::from_utf8(out).unwrap();
                assert!(
                    list_text.contains("Bank 1: Default (default) [active]"),
                    "{list_text}"
                );
                assert!(
                    list_text.contains("slot 1   test-tone  \"Test tone\"  [one-shot]"),
                    "{list_text}"
                );
                assert!(
                    list_text.contains("-21.5 LUFS, auto +3.5 dB"),
                    "{list_text}"
                );
                assert!(
                    list_text.contains("[UNAVAILABLE: missing audio file]"),
                    "{list_text}"
                );

                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::List {
                        bank: Some("2".into()),
                    },
                    client,
                    true,
                    &mut out,
                )
                .unwrap();
                let v: serde_json::Value =
                    serde_json::from_str(String::from_utf8(out).unwrap().trim()).unwrap();
                assert_eq!(v["banks"].as_array().unwrap().len(), 1);
                assert_eq!(v["banks"][0]["id"], "sfx");

                // 2. play by 1-based slot (resolves slot 1 -> test-tone via SoundboardList)
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Play {
                        target: "1".into(),
                        bank: None,
                        cue_only: true,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let play_text = String::from_utf8(out).unwrap();
                assert!(
                    play_text.contains(
                        "Playing 'Test tone' (test-tone) from bank 'default' (cue only)."
                    ),
                    "{play_text}"
                );

                // 3. play by numeric bank index + numeric slot (bank 2, slot 3 -> sfx/airhorn)
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Play {
                        target: "3".into(),
                        bank: Some("2".into()),
                        cue_only: false,
                    },
                    client,
                    true,
                    &mut out,
                )
                .unwrap();
                let v: serde_json::Value =
                    serde_json::from_str(String::from_utf8(out).unwrap().trim()).unwrap();
                assert_eq!(v["active_bank_id"], "sfx");
                assert_eq!(v["active_pads"][0]["pad_id"], "airhorn");

                // 4. play by pad id directly
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Play {
                        target: "airhorn".into(),
                        bank: Some("sfx".into()),
                        cue_only: false,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(
                    s.contains("Playing 'Airhorn' (airhorn) from bank 'sfx'."),
                    "{s}"
                );

                // 5. stop by 1-based slot + fade-ms
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Stop {
                        target: "1".into(),
                        bank: None,
                        fade_ms: Some(200),
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let stop_text = String::from_utf8(out).unwrap();
                assert!(
                    stop_text.contains("Stopped 'test-tone' (fade 200 ms)"),
                    "{stop_text}"
                );

                // 6. stop-all
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::StopAll { fade_ms: Some(150) },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let stop_all_text = String::from_utf8(out).unwrap();
                assert!(
                    stop_all_text.contains("Stopped all soundboard pads (fade 150 ms)."),
                    "{stop_all_text}"
                );

                // 7. level query (no flags -> SoundboardStatus) & update (--gain-db, --mute, --duck, --cue, --virtual)
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Level {
                        gain_db: None,
                        mute: None,
                        duck: None,
                        cue_only: None,
                        send_to_virtual_source: None,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let lvl_status = String::from_utf8(out).unwrap();
                assert!(
                    lvl_status.contains("-3.0 dB, unmuted, ducking on"),
                    "{lvl_status}"
                );

                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Level {
                        gain_db: Some(-6.0),
                        mute: Some(true),
                        duck: Some(false),
                        cue_only: Some(true),
                        send_to_virtual_source: Some(true),
                    },
                    client,
                    true,
                    &mut out,
                )
                .unwrap();
                let v: serde_json::Value =
                    serde_json::from_str(String::from_utf8(out).unwrap().trim()).unwrap();
                assert_eq!(v["gain_db"], -6.0);
                assert_eq!(v["mute"], true);
                assert_eq!(v["duck"], false);
                assert_eq!(v["cue_only"], true);
                assert_eq!(v["send_to_virtual_source"], true);
            },
        );
    }

    #[test]
    fn retry_parses_and_virtual_on_is_left_to_the_service() {
        assert_eq!(
            parse_args(s(&["soundboard", "retry"])).unwrap().command,
            Command::Soundboard(SoundboardCommand::Retry)
        );
        assert!(parse_args(s(&["soundboard", "retry", "now"])).is_err());
        // The service decides: it refuses 'on' while Norse Voice Mix is off.
        assert!(parse_args(s(&["soundboard", "level", "--virtual", "on"])).is_ok());
        assert!(parse_args(s(&["soundboard", "level", "--virtual=off"])).is_ok());
        assert!(SOUNDBOARD_HELP.contains("  retry "));
    }

    #[test]
    fn mock_daemon_runs_retry() {
        run_with_mock(
            |req| match req {
                Request::SoundboardRetry => Response::SoundboardStatus {
                    status: sample_status(Some("default")),
                },
                other => Response::Error {
                    message: format!("unexpected {other:?}"),
                },
            },
            |client| {
                let mut out = Vec::new();
                run_soundboard(SoundboardCommand::Retry, client, false, &mut out).unwrap();
                let text = String::from_utf8(out).unwrap();
                assert!(text.contains("The soundboard is on again."), "{text}");
            },
        );
    }

    #[test]
    fn mock_daemon_handles_soundboard_bank_and_errors() {
        run_with_mock(
            |req| {
                match req {
                Request::SoundboardList { .. } => Response::SoundboardList {
                    banks: sample_banks(),
                    status: sample_status(Some("default")),
                },
                Request::SoundboardSelectBank { bank_id } => {
                    let banks = sample_banks();
                    if banks.iter().any(|b| b.id == bank_id) {
                        Response::SoundboardStatus {
                            status: sample_status(Some(&bank_id)),
                        }
                    } else {
                        Response::Error {
                            message: format!("Soundboard bank {bank_id:?} was not found."),
                        }
                    }
                }
                Request::SoundboardPlay { .. } => Response::Error {
                    message: "Playing soundboard clips while recording requires enabling 'Allow the assistant to trigger soundboard clips'.".into(),
                },
                other => panic!("unexpected request: {other:?}"),
            }
            },
            |client| {
                // List banks via `soundboard bank`
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Bank { target: None },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(s.contains("* Bank 1: Default (default, 2 pads)"), "{s}");
                assert!(s.contains("  Bank 2: Sound FX (sfx, 1 pad)"), "{s}");

                // JSON output for `soundboard bank`
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Bank { target: None },
                    client,
                    true,
                    &mut out,
                )
                .unwrap();
                let v: serde_json::Value =
                    serde_json::from_str(String::from_utf8(out).unwrap().trim()).unwrap();
                assert_eq!(v["active_bank_id"], "default");
                assert_eq!(v["banks"].as_array().unwrap().len(), 2);

                // Checking already-active bank succeeds
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Bank {
                        target: Some(BankTarget::Number(1)),
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(
                    s.contains("Active soundboard bank: Default (default, bank 1)."),
                    "{s}"
                );

                // Switching to another bank sends SoundboardSelectBank and reports the new active bank
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Bank {
                        target: Some(BankTarget::Next),
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let s = String::from_utf8(out).unwrap();
                assert!(
                    s.contains("Active soundboard bank: Sound FX (sfx, bank 2)."),
                    "{s}"
                );

                // JSON output when switching bank
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Bank {
                        target: Some(BankTarget::Id("sfx".into())),
                    },
                    client,
                    true,
                    &mut out,
                )
                .unwrap();
                let v: serde_json::Value =
                    serde_json::from_str(String::from_utf8(out).unwrap().trim()).unwrap();
                assert_eq!(v["active_bank_id"], "sfx");
                assert_eq!(v["bank"]["id"], "sfx");

                // Missing slot errors cleanly
                let mut out = Vec::new();
                let err = run_soundboard(
                    SoundboardCommand::Play {
                        target: "12".into(),
                        bank: None,
                        cue_only: false,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap_err();
                assert!(err.to_string().contains("No pad in slot 12"), "{err}");

                // Out-of-range slot errors cleanly
                let mut out = Vec::new();
                let err = run_soundboard(
                    SoundboardCommand::Play {
                        target: "0".into(),
                        bank: None,
                        cue_only: false,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap_err();
                assert!(err.to_string().contains("out of range"), "{err}");

                // Service Response::Error propagates cleanly
                let mut out = Vec::new();
                let err = run_soundboard(
                    SoundboardCommand::Play {
                        target: "test-tone".into(),
                        bank: None,
                        cue_only: false,
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap_err();
                assert!(err.to_string().contains("Allow the assistant"), "{err}");
            },
        );
    }

    #[test]
    fn formats_soundboard_and_loopback_watch_events() {
        let banks = sample_banks();
        let mut status = sample_status(Some("default"));
        status.active_pads.push(SoundboardActivePad {
            bank_id: "default".into(),
            pad_id: "test-tone".into(),
            label: "Test tone".into(),
            cue_only: true,
            position_ms: 100,
            duration_ms: Some(1000),
            remaining_ms: Some(900),
            by: StudioCaller::User,
        });

        let changed = Event::SoundboardChanged {
            banks,
            status: Box::new(status.clone()),
        };
        assert_eq!(
            format_soundboard_event(&changed).as_deref(),
            Some("Soundboard changed: 2 banks, 3 pads, 1 active")
        );

        let state_ev = Event::SoundboardState {
            status: Box::new(status),
        };
        let state_line = format_soundboard_event(&state_ev).unwrap();
        assert!(state_line.contains("playing test-tone"), "{state_line}");
        assert!(state_line.contains("-3.0 dB, ducking"), "{state_line}");

        let mut unavail = sample_status(None);
        unavail.available = false;
        unavail.reason = Some("PipeWire unavailable".into());
        assert_eq!(
            format_soundboard_event(&Event::SoundboardState {
                status: Box::new(unavail),
            })
            .as_deref(),
            Some("Soundboard: unavailable (PipeWire unavailable)")
        );

        let loopback = Event::LoopbackResult {
            device: "sim-podmic-usb".into(),
            state: LoopbackState::Completed,
            result: Some(Box::new(LoopbackResult {
                latency_samples: 937.2,
                latency_ms: 19.525,
                sample_rate: 48_000,
                snr_db: 24.1,
                peak_snr_db: 31.0,
                confidence: 0.96,
                actual_quantum: Some(256),
                warnings: vec![],
            })),
            error: None,
        };
        let lb_line = crate::studio::format_studio_event(&loopback).unwrap();
        assert!(lb_line.contains("19.52 ms"), "{lb_line}");
        assert!(lb_line.contains("937.2 samples"), "{lb_line}");
        assert!(lb_line.contains("confidence 96%"), "{lb_line}");
    }
    fn sb_cmd(v: &[&str]) -> Result<SoundboardCommand, String> {
        let mut args = vec!["soundboard".to_owned()];
        args.extend(v.iter().map(|x| x.to_string()));
        match parse_args(args)?.command {
            Command::Soundboard(c) => Ok(c),
            other => panic!("not a soundboard command: {other:?}"),
        }
    }

    #[test]
    fn parses_import_export_and_library_commands() {
        let SoundboardCommand::Import {
            path,
            bank,
            new_banks,
            link_only,
            max_files,
            info,
        } = sb_cmd(&[
            "import",
            "Sounds/pack",
            "--bank",
            "2",
            "--new-banks",
            "--link",
            "--max-files=40",
            "--license",
            "CC BY 4.0",
            "--author=Jane",
            "--source-url",
            "https://example.org",
            "--tag",
            "ui",
            "--tag",
            "click",
        ])
        .unwrap()
        else {
            panic!("import");
        };
        assert_eq!(path, "Sounds/pack");
        assert_eq!(bank.as_deref(), Some("2"));
        assert!(new_banks && link_only);
        assert_eq!(max_files, Some(40));
        assert_eq!(info.license.as_deref(), Some("CC BY 4.0"));
        assert_eq!(info.author.as_deref(), Some("Jane"));
        assert_eq!(info.tags, Some(vec!["ui".to_owned(), "click".to_owned()]));

        for bad in [
            &["import"][..],
            &["import", "a", "b"],
            &["import", "a", "--max-files", "0"],
            &["import", "a", "--max-files", "257"],
            &["import", "a", "--nope"],
            &["export-bank", "one"],
            &["export-bank", "a", "b", "c"],
            &["import-bank"],
            &["clip-info", "abc"],
            &["credits", "extra"],
            &["library", "extra"],
        ] {
            assert!(sb_cmd(bad).is_err(), "{bad:?} should be refused");
        }
        assert_eq!(
            sb_cmd(&["export-bank", "show", "out"]).unwrap(),
            SoundboardCommand::ExportBank {
                bank: "show".into(),
                folder: "out".into()
            }
        );
        assert_eq!(
            sb_cmd(&["import-bank", "out"]).unwrap(),
            SoundboardCommand::ImportBank {
                folder: "out".into()
            }
        );
        let SoundboardCommand::ClipInfo { info, .. } =
            sb_cmd(&["clip-info", "ab", "--license", "-", "--tags", "a,b"]).unwrap()
        else {
            panic!();
        };
        assert_eq!(info.license.as_deref(), Some(""));
        assert_eq!(info.tags, Some(vec!["a".to_owned(), "b".to_owned()]));
    }

    #[test]
    fn import_report_says_how_many_were_added_and_why_the_rest_were_not() {
        let report = SoundboardImportReport {
            found: 4,
            added: 2,
            over_limit: 3,
            ignored_non_audio: 1,
            skipped: vec![
                nv_ipc::SoundboardImportSkip {
                    name: "a/b.wav".into(),
                    reason: SoundboardSkipReason::Duplicate,
                    detail: None,
                },
                nv_ipc::SoundboardImportSkip {
                    name: "c.wav".into(),
                    reason: SoundboardSkipReason::NoRoom,
                    detail: None,
                },
            ],
            banks_created: vec!["pack".into()],
            ..SoundboardImportReport::default()
        };
        let text = format_import_report(&report);
        assert!(text.starts_with("Added 2 of 4 sound(s)."), "{text}");
        assert!(text.contains("made new bank 'pack'"));
        assert!(text.contains("skipped a/b.wav: the same sound is already in this import"));
        assert!(text.contains("skipped c.wav: no free pad"));
        assert!(text.contains("3 more audio file(s)"));
        assert!(text.contains("1 file(s) were not audio"));
        assert!(text.contains("--new-banks"));
    }

    #[test]
    fn put_parses_and_sends_the_sha_bank_and_zero_based_slot() {
        let sha = "ab".repeat(32);
        assert_eq!(
            sb_cmd(&["put", &sha, "--bank", "2", "--slot", "3"]).unwrap(),
            SoundboardCommand::Put {
                sha256: sha.clone(),
                bank: Some("2".into()),
                slot: Some(3),
            }
        );
        assert_eq!(
            sb_cmd(&["put", &sha]).unwrap(),
            SoundboardCommand::Put {
                sha256: sha.clone(),
                bank: None,
                slot: None,
            }
        );
        for bad in [
            &["put"][..],
            &["put", "a", "b"],
            &["put", "a", "--slot", "0"],
            &["put", "a", "--slot", "17"],
            &["put", "a", "--nope"],
        ] {
            assert!(sb_cmd(bad).is_err(), "{bad:?} should be refused");
        }
        let want = sha.clone();
        run_with_mock(
            move |req| match req {
                Request::SoundboardList { .. } => Response::SoundboardList {
                    banks: sample_banks(),
                    status: sample_status(Some("default")),
                },
                Request::SoundboardPutLibraryClip {
                    sha256,
                    bank_id,
                    slot,
                    by,
                } => {
                    assert_eq!(sha256, want);
                    assert_eq!(bank_id.as_deref(), Some("sfx"));
                    assert_eq!(slot, Some(4), "the slot on the command line counts from 1");
                    assert_eq!(by, StudioCaller::User);
                    Response::SoundboardPad {
                        bank_id: "sfx".into(),
                        pad: sample_pad("x", "Whoosh", Some(4), SoundboardPlayMode::OneShot),
                    }
                }
                other => panic!("unexpected {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Put {
                        sha256: sha.clone(),
                        bank: Some("2".into()),
                        slot: Some(5),
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&out),
                    "Put 'Whoosh' on slot 5 of bank 'sfx'.\n"
                );
            },
        );
    }

    #[test]
    fn generate_and_recipes_parse_with_their_limits() {
        assert_eq!(sb_cmd(&["recipes"]).unwrap(), SoundboardCommand::Recipes);
        assert!(sb_cmd(&["recipes", "x"]).is_err());
        assert_eq!(
            sb_cmd(&[
                "generate",
                "censor-beep",
                "--length",
                "500",
                "--pitch",
                "-3",
                "--brightness=80",
                "--bank",
                "2",
                "--slot",
                "4"
            ])
            .unwrap(),
            SoundboardCommand::Generate {
                recipe: "censor-beep".into(),
                params: SoundboardSynthParams {
                    length_ms: Some(500),
                    pitch: Some(-3.0),
                    brightness: Some(80.0),
                },
                bank: Some("2".into()),
                slot: Some(4),
                library_only: false,
                preview: false,
            }
        );
        assert_eq!(
            sb_cmd(&["generate", "ding", "--library-only"]).unwrap(),
            SoundboardCommand::Generate {
                recipe: "ding".into(),
                params: SoundboardSynthParams::default(),
                bank: None,
                slot: None,
                library_only: true,
                preview: false,
            }
        );
        assert!(matches!(
            sb_cmd(&["generate", "ding", "--preview"]).unwrap(),
            SoundboardCommand::Generate { preview: true, .. }
        ));
        for bad in [
            &["generate"][..],
            &["generate", "a", "b"],
            &["generate", "ding", "--pitch", "13"],
            &["generate", "ding", "--pitch", "high"],
            &["generate", "ding", "--brightness", "101"],
            &["generate", "ding", "--length", "-5"],
            &["generate", "ding", "--slot", "0"],
            &["generate", "ding", "--library-only", "--slot", "2"],
            &["generate", "ding", "--preview", "--bank", "1"],
            &["generate", "ding", "--loud"],
        ] {
            assert!(sb_cmd(bad).is_err(), "{bad:?} should be refused");
        }
        assert!(SOUNDBOARD_HELP.contains("generate <recipe>"));
        assert!(SOUNDBOARD_HELP.contains("recipes"));
    }

    #[test]
    fn generate_sends_a_zero_based_slot_and_preview_stores_nothing() {
        run_with_mock(
            |req| match req {
                Request::SoundboardGenerateSound {
                    recipe,
                    slot,
                    library_only,
                    by,
                    ..
                } => {
                    assert_eq!(recipe, "ding");
                    assert_eq!(slot, Some(2), "the slot on the command line counts from 1");
                    assert!(!library_only);
                    assert_eq!(by, StudioCaller::User);
                    Response::SoundboardGenerated {
                        sound: nv_ipc::SoundboardGeneratedSound {
                            sha256: "a".repeat(64),
                            title: "Ding".into(),
                            recipe: "ding".into(),
                            file: "a.wav".into(),
                            duration_ms: 1_500,
                            params: SoundboardSynthParams::default(),
                            info: nv_ipc::SoundboardClipInfo::default(),
                        },
                        bank_id: Some("default".into()),
                        pad: Some(Box::new(sample_pad(
                            "ding",
                            "Ding",
                            Some(2),
                            SoundboardPlayMode::OneShot,
                        ))),
                    }
                }
                Request::SoundboardPreviewSound { recipe, .. } => {
                    assert_eq!(recipe, "pop");
                    Response::SoundboardPreview { duration_ms: 120 }
                }
                Request::SoundboardRecipes => Response::SoundboardRecipes {
                    recipes: vec![SoundboardRecipe {
                        id: "ding".into(),
                        name: "Ding".into(),
                        description: "One bell-like ding.".into(),
                        default_length_ms: 1_500,
                        min_length_ms: 300,
                        max_length_ms: 5_000,
                        min_pitch: -12.0,
                        max_pitch: 12.0,
                        brightness_does: "makes the upper bell tones stronger".into(),
                    }],
                },
                other => panic!("unexpected {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_soundboard(
                    sb_cmd(&["generate", "ding", "--slot", "3"]).unwrap(),
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                let text = String::from_utf8_lossy(&out).into_owned();
                assert!(
                    text.starts_with(
                        "Made 'Ding' (1500 ms) and put it on slot 3 of bank 'default'."
                    ),
                    "{text}"
                );
                let mut out = Vec::new();
                run_soundboard(
                    sb_cmd(&["generate", "pop", "--preview"]).unwrap(),
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                assert!(String::from_utf8_lossy(&out).contains("Nothing was stored"));
                let mut out = Vec::new();
                run_soundboard(SoundboardCommand::Recipes, client, false, &mut out).unwrap();
                let text = String::from_utf8_lossy(&out).into_owned();
                assert!(
                    text.contains("ding") && text.contains("300-5000 ms"),
                    "{text}"
                );
            },
        );
    }

    #[test]
    fn the_import_report_names_the_pads_that_send_to_the_virtual_source() {
        let report = SoundboardImportReport {
            found: 2,
            added: 2,
            routed_to_virtual_source: vec!["Intro".into(), "Outro".into()],
            ..SoundboardImportReport::default()
        };
        let text = format_import_report(&report);
        assert!(
            text.contains("2 pad(s) send to the Norse Voice Mix source: Intro, Outro"),
            "{text}"
        );
        assert!(
            !format_import_report(&SoundboardImportReport::default()).contains("Norse Voice Mix")
        );
    }

    #[test]
    fn mock_daemon_drives_folder_import_export_import_bank_and_credits() {
        let tmp = TempSock::new();
        let folder = tmp.dir.join("pack");
        std::fs::create_dir_all(&folder).unwrap();
        let folder_abs = folder.clone();
        let export_dir = tmp.dir.join("out");
        let export_expected = export_dir.clone();
        run_with_mock(
            move |req| match req {
                Request::SoundboardList { .. } => Response::SoundboardList {
                    banks: sample_banks(),
                    status: sample_status(Some("default")),
                },
                Request::SoundboardImportFolder {
                    folder,
                    bank_id,
                    new_banks,
                    max_files,
                    info,
                    by,
                    ..
                } => {
                    assert_eq!(by, StudioCaller::User);
                    assert_eq!(folder, folder_abs);
                    assert_eq!(bank_id.as_deref(), Some("default"));
                    assert!(new_banks);
                    assert_eq!(max_files, Some(10));
                    assert_eq!(info.unwrap().license.as_deref(), Some("CC0"));
                    Response::SoundboardImportReport {
                        report: SoundboardImportReport {
                            found: 2,
                            added: 2,
                            ..SoundboardImportReport::default()
                        },
                    }
                }
                Request::SoundboardExportBank {
                    bank_id, folder, ..
                } => {
                    assert_eq!(bank_id, "default");
                    assert_eq!(folder, export_expected);
                    Response::SoundboardBankExport {
                        export: nv_ipc::SoundboardBankExport {
                            bank_id,
                            folder,
                            pads: 1,
                            clips: 1,
                            skipped: Vec::new(),
                        },
                    }
                }
                Request::SoundboardImportBank { .. } => Response::SoundboardImportReport {
                    report: SoundboardImportReport {
                        found: 1,
                        added: 1,
                        banks_created: vec!["copy".into()],
                        ..SoundboardImportReport::default()
                    },
                },
                Request::SoundboardCredits { bank_id } => {
                    assert_eq!(bank_id.as_deref(), Some("default"));
                    Response::SoundboardCredits {
                        credits: nv_ipc::SoundboardCreditsInfo {
                            text: "Sound credits\n\"x\" by Jane (CC BY 4.0)\n".into(),
                            credited: 1,
                            ..Default::default()
                        },
                    }
                }
                other => panic!("unexpected {other:?}"),
            },
            |client| {
                let mut out = Vec::new();
                run_soundboard(
                    SoundboardCommand::Import {
                        path: folder.to_string_lossy().into_owned(),
                        bank: Some("1".into()),
                        new_banks: true,
                        link_only: false,
                        max_files: Some(10),
                        info: SoundboardClipInfoPatch {
                            license: Some("CC0".into()),
                            ..Default::default()
                        },
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                assert!(String::from_utf8_lossy(&out).starts_with("Added 2 of 2"));

                out.clear();
                run_soundboard(
                    SoundboardCommand::ExportBank {
                        bank: "default".into(),
                        folder: export_dir.to_string_lossy().into_owned(),
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                assert!(String::from_utf8_lossy(&out).contains("Exported bank 'default'"));

                out.clear();
                run_soundboard(
                    SoundboardCommand::ImportBank {
                        folder: export_dir.to_string_lossy().into_owned(),
                    },
                    client,
                    true,
                    &mut out,
                )
                .unwrap();
                let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
                assert_eq!(v["added"], 1);
                assert_eq!(v["banks_created"][0], "copy");

                out.clear();
                run_soundboard(
                    SoundboardCommand::Credits {
                        bank: Some("default".into()),
                    },
                    client,
                    false,
                    &mut out,
                )
                .unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&out),
                    "Sound credits\n\"x\" by Jane (CC BY 4.0)\n"
                );
            },
        );
    }
}
