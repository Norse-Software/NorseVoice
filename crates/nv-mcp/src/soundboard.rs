//! Soundboard MCP tools (D17.33, SB7).
//!
//! Enforces assistant safety rules on top of `norse-voiced`:
//! * `soundboard_configure_pad` validates `audio_path` with a symlink-safe `$HOME` check (no `..`,
//!   no hidden `.*` components, regular file inside `$HOME`, supported audio extension, <= 50 MB,
//!   and <= 15 minutes via `nv-soundboard`), plus `±6 dB` per-call step bounds on `gain_db`;
//! * `soundboard_play` enforces at most 2 starts per second and refuses playback while recording,
//!   counting in, paused, or while the `Norse Voice Mix` virtual source is active unless
//!   `allow_agent_soundboard` is enabled by the person in Norse Voice;
//! * `soundboard_stop` and `soundboard_stop_all` are ALWAYS allowed without recording lock,
//!   virtual-source lock, or rate limit;
//! * `soundboard_set_level` enforces `±6 dB` per-call gain steps, the recording/virtual-source
//!   lock, blocks enabling `send_to_virtual_source`, and counts toward the 5 writes/sec limit;
//! * `soundboard_import_folder`, `soundboard_export_bank` and `soundboard_import_bank` accept only
//!   non-hidden folders inside `$HOME` (no `..`, symlinks resolved), each counts as one write, and
//!   the service adds the file cap, the size limits and one undoable "Assistant" step;
//! * `soundboard_put_library_clip` (a library sound on an empty pad, found by sha256) is held back
//!   like `soundboard_import_folder` and counts as one write;
//! * `soundboard_generate_sound` (D17.44: a sound made by code from a recipe, into the library
//!   and by default onto an empty pad) is held back like `soundboard_import_folder` and counts as
//!   one write; `soundboard_list_sound_recipes` is read-only. The assistant cannot preview a
//!   sound (the service refuses `SoundboardPreviewSound` for MCP);
//! * `soundboard_set_clip_info` (license, author, source link, tags) counts as one write;
//!   `soundboard_library_list` and `soundboard_credits` are read-only;
//! * `soundboard_undo` undoes the assistant's latest soundboard change (bank, pad, or level) when
//!   at the top of the soundboard undo stack, enforces the recording/virtual-source lock, and
//!   counts toward the 5 writes/sec limit.

use crate::NorseVoiceMcp;
use crate::limits;
use crate::script::{opt_bool_arg, opt_u64_arg};
use crate::studio::opt_str_arg;
use crate::tools::{Args, Conn, ok_json, read_only, str_arg, tool, unexpected, write};
use nv_ipc::{
    Request, Response, SoundboardBank, SoundboardClipInfoPatch, SoundboardPad, SoundboardPadTint,
    SoundboardPlayMode, SoundboardStatus, SoundboardSynthParams, StudioCaller,
    StudioTransportState,
};
use nv_soundboard::{
    DecodeLimits, MAX_FADE_MS, MAX_MANUAL_GAIN_DB, MAX_PADS_PER_BANK, MIN_MANUAL_GAIN_DB,
    validate_id, validate_name,
};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Value as J, json};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Minimum soundboard master bus gain in dB (matches `nv-daemon`).
const MIN_BUS_GAIN_DB: f32 = -60.0;
/// Maximum soundboard master bus gain in dB (matches `nv-daemon`).
const MAX_BUS_GAIN_DB: f32 = 12.0;

/// Soundboard MCP tools (SB7).
pub(crate) fn tool_list() -> Vec<Tool> {
    vec![
        tool(
            "soundboard_list",
            "List soundboard banks and pads (or a single bank when bank_id is given), including \
             pad ids, labels, grid slots, play modes, trim/fade settings, gain, routing, LUFS \
             normalization metadata, active playback state, and live soundboard status. Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "bank_id": {
                        "type": "string",
                        "description": "Optional bank id to list only one bank."
                    }
                }
            }),
            read_only(),
        ),
        tool(
            "soundboard_status",
            "Read live soundboard status: master bus gain_db, mute, duck, global cue_only, \
             send_to_virtual_source, virtual_source_active, allow_agent_soundboard, surface_open, \
             lease_active, RustGuard availability, active bank, and currently playing pads. \
             Read-only.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "soundboard_create_bank",
            "Create a new empty soundboard bank (maximum 8 banks; existing ids are refused). \
             Deleting or renaming banks is only done by the person in Norse Voice. Counts as one \
             write toward the 5 writes/sec limit and is recorded as one undoable \"Assistant\" \
             step.",
            json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Display name for the new bank (1 to 64 characters)."
                    },
                    "id": {
                        "type": "string",
                        "description": "Optional lowercase bank id ([a-z0-9][a-z0-9_-]*). Derived from name when omitted."
                    }
                },
                "required": ["name"]
            }),
            write(),
        ),
        tool(
            "soundboard_configure_pad",
            "Create or update a soundboard pad in a bank (slot, label, tint, mode, trim, fades, \
             normalization, manual gain_db, send_to_virtual_source, cue_only, or audio_path). \
             Audio clips must be existing non-hidden regular files inside $HOME (<= 50 MB, <= 15 \
             minutes). gain_db moves at most 6 dB per call (-24 to +12 dB). Counts as one write \
             toward the 5 writes/sec limit and is recorded as one undoable \"Assistant\" step.",
            json!({
                "type": "object",
                "properties": {
                    "bank_id": {
                        "type": "string",
                        "description": "Bank id from soundboard_list."
                    },
                    "pad_id": {
                        "type": "string",
                        "description": "Pad id ([a-z0-9][a-z0-9_-]*, 1 to 64 chars)."
                    },
                    "slot": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 15,
                        "description": "Optional 0-based grid slot (0 to 15)."
                    },
                    "label": {
                        "type": "string",
                        "description": "Optional display label (1 to 64 characters)."
                    },
                    "tint": {
                        "type": "string",
                        "enum": ["neutral", "accent", "success", "warning", "danger", "muted"],
                        "description": "Optional semantic palette tint."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["one-shot", "toggle", "hold", "loop"],
                        "description": "Optional playback trigger mode."
                    },
                    "trim_start_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional trim start offset in milliseconds."
                    },
                    "trim_end_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional trim end offset in milliseconds (must exceed trim_start_ms)."
                    },
                    "fade_in_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 10000,
                        "description": "Optional fade-in duration in milliseconds (0 to 10000)."
                    },
                    "fade_out_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 10000,
                        "description": "Optional fade-out duration in milliseconds (0 to 10000)."
                    },
                    "normalize": {
                        "type": "boolean",
                        "description": "Optional automatic LUFS normalization flag."
                    },
                    "gain_db": {
                        "type": "number",
                        "minimum": -24.0,
                        "maximum": 12.0,
                        "description": "Optional manual per-pad gain offset in dB (-24 to +12 dB, at most 6 dB step per call)."
                    },
                    "send_to_virtual_source": {
                        "type": "boolean",
                        "description": "Optional per-pad routing flag for the Norse Voice Mix virtual source (the assistant may turn it off, never on)."
                    },
                    "cue_only": {
                        "type": "boolean",
                        "description": "Optional per-pad private headphone-only monitor flag."
                    },
                    "audio_path": {
                        "type": "string",
                        "description": "Optional path to a non-hidden audio file inside $HOME (<= 50 MB, <= 15 minutes). Required when creating a new pad."
                    },
                    "link_only": {
                        "type": "boolean",
                        "description": "Optional: when true with audio_path, link the external file instead of copying it (default false)."
                    }
                },
                "required": ["bank_id", "pad_id"]
            }),
            write(),
        ),
        tool(
            "soundboard_play",
            "Trigger playback of a soundboard pad. Rate-limited to at most 2 starts per second. \
             Blocked during active recording/pause or while the Norse Voice Mix virtual source is \
             active unless \"Allow the assistant to trigger soundboard clips\" is enabled in Norse \
             Voice.",
            json!({
                "type": "object",
                "properties": {
                    "pad_id": {
                        "type": "string",
                        "description": "Pad id from soundboard_list."
                    },
                    "bank_id": {
                        "type": "string",
                        "description": "Optional bank id (defaults to active or first bank)."
                    },
                    "cue_only": {
                        "type": "boolean",
                        "description": "Optional: play only to local headphones (Monitor), never to recording or virtual source (default false)."
                    }
                },
                "required": ["pad_id"]
            }),
            write(),
        ),
        tool(
            "soundboard_stop",
            "Stop one playing soundboard pad with an optional fade-out in milliseconds. Always \
             allowed without confirmation, never blocked by recording or virtual-source locks, \
             and never rate-limited.",
            json!({
                "type": "object",
                "properties": {
                    "pad_id": {
                        "type": "string",
                        "description": "Pad id to stop."
                    },
                    "fade_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 10000,
                        "description": "Optional fade-out duration in milliseconds (defaults to the pad's fade_out_ms)."
                    }
                },
                "required": ["pad_id"]
            }),
            write(),
        ),
        tool(
            "soundboard_stop_all",
            "Stop all playing soundboard pads with an optional fade-out in milliseconds. Always \
             allowed without confirmation, never blocked by recording or virtual-source locks, \
             and never rate-limited.",
            json!({
                "type": "object",
                "properties": {
                    "fade_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 10000,
                        "description": "Optional fade-out duration in milliseconds."
                    }
                }
            }),
            write(),
        ),
        tool(
            "soundboard_set_level",
            "Adjust soundboard master bus gain_db (-60 to +12 dB, at most 6 dB per call), mute, \
             duck, global cue_only, or send_to_virtual_source (MCP cannot enable virtual-source \
             routing). Blocked during active recording or virtual-source streaming unless \"Allow \
             the assistant to trigger soundboard clips\" is enabled. Counts as one write toward \
             the 5 writes/sec limit.",
            json!({
                "type": "object",
                "properties": {
                    "gain_db": {
                        "type": "number",
                        "minimum": -60.0,
                        "maximum": 12.0,
                        "description": "Optional master soundboard bus gain in dB (-60 to +12 dB, at most 6 dB step per call)."
                    },
                    "mute": {
                        "type": "boolean",
                        "description": "Optional master soundboard mute flag."
                    },
                    "duck": {
                        "type": "boolean",
                        "description": "Optional background ducking flag."
                    },
                    "cue_only": {
                        "type": "boolean",
                        "description": "Optional global cue-only (local headphones only) flag."
                    },
                    "send_to_virtual_source": {
                        "type": "boolean",
                        "description": "Optional virtual-source routing flag (MCP may disable it, never enable it)."
                    }
                }
            }),
            write(),
        ),
        tool(
            "soundboard_import_folder",
            "Import every audio file in a folder (searched recursively, at most 256 files) onto free \
             pads. The same sound (SHA-256) is added once, and a sound already on a pad is skipped. \
             Fills the free pads of bank_id (default: the selected bank); with new_banks: true it \
             makes new banks for the rest (up to 8 banks). Hidden files and folders and links are \
             skipped. The folder must be a non-hidden folder inside $HOME; each file is at most 50 MB \
             and 15 minutes, and one call reads at most 512 MB (a file that is read counts, also a \
             duplicate); at most 10,000 folder entries are looked at. license, author, source_url and tags \
             are put on every imported clip. The answer says how many pads were added and which files \
             were skipped and why. Counts as one write toward the 5 writes/sec limit and is one \
             undoable \"Assistant\" step. While recording or streaming to the virtual source it is held \
             back, like soundboard_set_level, unless the person turned on 'Allow the assistant to \
             trigger soundboard clips'.",
            json!({
                "type": "object",
                "properties": {
                    "folder": {
                        "type": "string",
                        "description": "Absolute folder path inside $HOME (or starting with ~/)."
                    },
                    "bank_id": {
                        "type": "string",
                        "description": "Bank to fill first. Default: the selected bank."
                    },
                    "new_banks": {
                        "type": "boolean",
                        "description": "Make new banks when the bank is full (default false)."
                    },
                    "link_only": {
                        "type": "boolean",
                        "description": "Link the files instead of copying them (default false)."
                    },
                    "max_files": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 256,
                        "description": "Most files to look at (default and ceiling 256)."
                    },
                    "license": { "type": "string", "description": "License of the sounds, for example CC0 or CC BY 4.0." },
                    "author": { "type": "string", "description": "Author of the sounds." },
                    "source_url": { "type": "string", "description": "http(s) link to where the sounds came from." },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Up to 16 tags (lowercased, 32 characters each)."
                    }
                },
                "required": ["folder"]
            }),
            write(),
        ),
        tool(
            "soundboard_put_library_clip",
            "Put a sound from the clip library on an empty pad. The sound is found by its sha256 \
             (see soundboard_library_list) in the service's own library, and it keeps its license, \
             author, source_url and tags. Goes on slot (0-15) of bank_id, by default the first \
             empty slot of the selected bank. A pad that is not empty is never replaced: a slot in \
             use is refused. Counts as one write toward the 5 writes/sec limit and is one undoable \
             \"Assistant\" step. While recording or streaming to the virtual source it is held \
             back, like soundboard_import_folder, unless the person turned on 'Allow the assistant \
             to trigger soundboard clips'.",
            json!({
                "type": "object",
                "properties": {
                    "sha256": {
                        "type": "string",
                        "description": "64 hexadecimal characters, from soundboard_library_list."
                    },
                    "bank_id": {
                        "type": "string",
                        "description": "Bank to use. Default: the selected bank."
                    },
                    "slot": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 15,
                        "description": "Grid slot, which must be empty. Default: the first empty slot."
                    }
                },
                "required": ["sha256"]
            }),
            write(),
        ),
        tool(
            "soundboard_list_sound_recipes",
            "List the recipes of \"Generate a sound…\": sounds Norse Voice makes from code (censor \
             beep, countdown, ding, swoosh, riser, drum hit, rimshot, wrong buzzer, correct chime, \
             laser zap, pop, radio static, synthetic applause). Each recipe has an id, a name, \
             what it sounds like, its length limits in ms, the pitch range in semitones and what \
             its brightness control does. Read-only.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "soundboard_generate_sound",
            "Make a sound from a recipe (see soundboard_list_sound_recipes) and add it to the clip \
             library like an imported sound: a copy in the clips folder, measured for -18 LUFS, \
             with its name, the license \"CC0, generated with Norse Voice\" and the tags \
             \"generated\" and the recipe id. No sound file is downloaded; the sound is made by \
             code. By default it also goes on an empty pad: slot (0-15) of bank_id, else the first \
             empty slot of the selected bank. A pad that is not empty is never replaced. With \
             library_only: true it goes into the library only (then leave out bank_id and slot). \
             params sets length_ms (per recipe), pitch (-12 to 12 semitones, 0 = the recipe's \
             own) and brightness (0-100, 50 = the recipe's own); anything left out takes the \
             default. The same recipe and params always give the same sound. Counts as one write \
             toward the 5 writes/sec limit; on a pad it is one undoable \"Assistant\" step. While \
             recording or streaming to the virtual source it is held back, like \
             soundboard_import_folder, unless the person turned on 'Allow the assistant to \
             trigger soundboard clips'. You cannot preview the sound; the person can play it.",
            json!({
                "type": "object",
                "properties": {
                    "recipe": {
                        "type": "string",
                        "description": "Recipe id, for example censor-beep, ding or swoosh."
                    },
                    "params": {
                        "type": "object",
                        "properties": {
                            "length_ms": {
                                "type": "integer",
                                "minimum": 40,
                                "maximum": 10000,
                                "description": "Length in ms, within the recipe's limits."
                            },
                            "pitch": {
                                "type": "number",
                                "minimum": -12,
                                "maximum": 12,
                                "description": "Semitones up or down from the recipe's own pitch."
                            },
                            "brightness": {
                                "type": "number",
                                "minimum": 0,
                                "maximum": 100,
                                "description": "0 is dull, 100 is bright; 50 is the recipe's own."
                            }
                        }
                    },
                    "bank_id": {
                        "type": "string",
                        "description": "Bank to use. Default: the selected bank."
                    },
                    "slot": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 15,
                        "description": "Grid slot, which must be empty. Default: the first empty slot."
                    },
                    "library_only": {
                        "type": "boolean",
                        "description": "Only add the sound to the library, not to a pad. Default false."
                    }
                },
                "required": ["recipe"]
            }),
            write(),
        ),
        tool(
            "soundboard_library_list",
            "List the clip library: every clip on the banks (with the pads that use it) and the files \
             in the clips folder that no pad uses, with license, author, source_url, tags and sha256 \
             (the key for soundboard_set_clip_info). Optionally filter by query text (title, author, \
             license, tags, pad label) and tag. Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Text to search for (case-insensitive)." },
                    "tag": { "type": "string", "description": "Only clips with this tag." }
                }
            }),
            read_only(),
        ),
        tool(
            "soundboard_set_clip_info",
            "Set the license, author, source link or tags of a clip (all pads that use it). Empty \
             text clears a field; tags replace the old list. Counts as one write toward the 5 \
             writes/sec limit and is one undoable \"Assistant\" step. While recording or streaming to the \
             virtual source it is held back, like soundboard_set_level, unless the person turned on \
             'Allow the assistant to trigger soundboard clips'.",
            json!({
                "type": "object",
                "properties": {
                    "sha256": { "type": "string", "description": "Clip sha256 from soundboard_library_list." },
                    "license": { "type": "string", "description": "License, for example CC0 or CC BY 4.0 (max 64 characters)." },
                    "author": { "type": "string", "description": "Author (max 128 characters)." },
                    "source_url": { "type": "string", "description": "http(s) link to the source (max 512 characters)." },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Up to 16 tags; replaces the old list."
                    }
                },
                "required": ["sha256"]
            }),
            write(),
        ),
        tool(
            "soundboard_export_bank",
            "Export a bank as a folder: bank.toml and a clips/ folder with the sound files (linked \
             clips are copied in, but only sound files from inside $HOME). The folder must be new or empty and inside $HOME, and not \
             hidden. Nothing is overwritten. Counts as one write toward the 5 writes/sec limit.",
            json!({
                "type": "object",
                "properties": {
                    "bank_id": { "type": "string", "description": "Bank id from soundboard_list." },
                    "folder": {
                        "type": "string",
                        "description": "Absolute path of the new folder inside $HOME (or starting with ~/)."
                    }
                },
                "required": ["bank_id", "folder"]
            }),
            write(),
        ),
        tool(
            "soundboard_import_bank",
            "Import a bank folder made by soundboard_export_bank (or the app) as a new bank (at most \
             8 banks). Each sound is decoded again, and checked against its checksum when the bank file lists one. \
             The pads come in with routing to the virtual source off and a gain of at most ±6 dB, \
             whatever the bank file says. The folder must \
             be a non-hidden folder inside $HOME. Counts as one write toward the 5 writes/sec limit \
             and is one undoable \"Assistant\" step. While recording or streaming to the virtual source it is \
             held back, like soundboard_set_level, unless the person turned on 'Allow the assistant \
             to trigger soundboard clips'.",
            json!({
                "type": "object",
                "properties": {
                    "folder": {
                        "type": "string",
                        "description": "Absolute path of the bank folder inside $HOME (or starting with ~/)."
                    }
                },
                "required": ["folder"]
            }),
            write(),
        ),
        tool(
            "soundboard_credits",
            "Build the credit text for the sounds on a bank (or all banks): one line per sound whose \
             license asks for credit (CC BY and similar) with author and link, ready for a video \
             description. Also counts sounds that need no credit and sounds with no license info. \
             Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "bank_id": { "type": "string", "description": "Optional bank id; all banks when omitted." }
                }
            }),
            read_only(),
        ),
        tool(
            "list_soundboard_hits",
            "List the soundboard pads played while a take was recorded: pad id, bank, label, \
             start and end (seconds and raw frames) and who played it (\"you\" or \
             \"assistant\"). Only pads heard in the recording are listed, not cue-only ones. \
             Each has a number (\"hit\") for remove_soundboard_hit and restore_soundboard_hit, \
             and \"removed\" when it is taken out of the mix. Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id from list_takes." }
                },
                "required": ["take"]
            }),
            read_only(),
        ),
        tool(
            "soundboard_undo",
            "Undo the assistant's latest soundboard bank, pad, or master-level change if it is at \
             the top of the soundboard undo stack. Refuses if the latest change was made by the \
             person (\"you\"). Blocked during active recording or virtual-source streaming unless \
             \"Allow the assistant to trigger soundboard clips\" is enabled. Counts as one write \
             toward the 5 writes/sec limit.",
            json!({ "type": "object", "properties": {} }),
            write(),
        ),
    ]
}

/// Dispatches a soundboard tool call, returning `None` if `name` belongs elsewhere.
pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    args: &Args,
) -> Option<Result<CallToolResult, String>> {
    match name {
        "soundboard_list" => Some(soundboard_list(server, args)),
        "soundboard_status" => Some(soundboard_status(server)),
        "list_soundboard_hits" => Some(list_soundboard_hits(server, args)),
        "soundboard_create_bank" => Some(soundboard_create_bank(server, args)),
        "soundboard_configure_pad" => Some(soundboard_configure_pad(server, args)),
        "soundboard_play" => Some(soundboard_play(server, args)),
        "soundboard_stop" => Some(soundboard_stop(server, args)),
        "soundboard_stop_all" => Some(soundboard_stop_all(server, args)),
        "soundboard_set_level" => Some(soundboard_set_level(server, args)),
        "soundboard_undo" => Some(soundboard_undo(server)),
        "soundboard_import_folder" => Some(soundboard_import_folder(server, args)),
        "soundboard_put_library_clip" => Some(soundboard_put_library_clip(server, args)),
        "soundboard_list_sound_recipes" => Some(soundboard_list_sound_recipes(server)),
        "soundboard_generate_sound" => Some(soundboard_generate_sound(server, args)),
        "soundboard_library_list" => Some(soundboard_library_list(server, args)),
        "soundboard_set_clip_info" => Some(soundboard_set_clip_info(server, args)),
        "soundboard_export_bank" => Some(soundboard_export_bank(server, args)),
        "soundboard_import_bank" => Some(soundboard_import_bank(server, args)),
        "soundboard_credits" => Some(soundboard_credits(server, args)),
        _ => None,
    }
}

// -------------------------------------------------------------------------------------------------
// Read tools
// -------------------------------------------------------------------------------------------------

fn soundboard_list(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let bank_id = match opt_str_arg(args, "bank_id")? {
        Some(id) => {
            validate_id("bank", id).map_err(|e| e.to_string())?;
            Some(id.to_owned())
        }
        None => None,
    };

    let mut c = Conn::open(server)?;
    let (banks, status) = match c.call(&Request::SoundboardList { bank_id })? {
        Response::SoundboardList { banks, status } => (banks, status),
        other => return Err(unexpected(&other)),
    };
    let pad_count: usize = banks.iter().map(|b| b.pads.len()).sum();
    let note = format!(
        "Listed {} soundboard bank(s) with {pad_count} pad(s).",
        banks.len()
    );
    Ok(ok_json(&json!({
        "bank_count": banks.len(),
        "banks": banks.iter().map(bank_json).collect::<Vec<_>>(),
        "status": soundboard_status_value(&status),
        "note": note,
    })))
}

fn list_soundboard_hits(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let mut c = Conn::open(server)?;
    let (rate, hits) = match c.call(&Request::StudioListSoundboardHits {
        take: take.to_owned(),
    })? {
        Response::StudioSoundboardHits { rate, hits, .. } => (rate, hits),
        other => return Err(unexpected(&other)),
    };
    let secs = |f: u64| {
        if rate == 0 {
            0.0
        } else {
            (f as f64 / f64::from(rate) * 1000.0).round() / 1000.0
        }
    };
    let rendered: Vec<J> = hits
        .iter()
        .enumerate()
        .map(|(i, h)| {
            json!({
                "hit": i + 1,
                "removed": h.removed,
                "pad": h.pad,
                "bank": h.bank,
                "label": h.label,
                "from_frame": h.from_frame,
                "to_frame": h.to_frame,
                "from_secs": secs(h.from_frame),
                "to_secs": h.to_frame.map(secs),
                "by": h.by,
            })
        })
        .collect();
    let note = if rendered.is_empty() {
        "No soundboard pads were heard while this take was recorded."
    } else {
        "Times are in the raw recording (before cuts). The sounds are in the take's mix and in \
         Soundboard.wav when the take has one."
    };
    Ok(ok_json(&json!({
        "take": take,
        "hits": rendered,
        "note": note,
    })))
}

fn soundboard_status(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let status = fetch_soundboard_status(&mut c)?;
    let note = if !status.available {
        format!(
            "Soundboard playback is unavailable: {}.",
            status.reason.as_deref().unwrap_or("disabled")
        )
    } else if status.active_pads.is_empty() {
        "Soundboard is idle (no pads currently playing).".to_owned()
    } else {
        format!(
            "Soundboard has {} active pad(s) playing.",
            status.active_pads.len()
        )
    };
    Ok(ok_json(&soundboard_status_json(&status, &note)))
}

// -------------------------------------------------------------------------------------------------
// Write & playback tools
// -------------------------------------------------------------------------------------------------

fn soundboard_create_bank(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let name = str_arg(args, "name")?;
    validate_name("bank", name).map_err(|e| e.to_string())?;
    let id = match opt_str_arg(args, "id")? {
        Some(raw_id) => {
            validate_id("bank", raw_id).map_err(|e| e.to_string())?;
            Some(raw_id.to_owned())
        }
        None => None,
    };

    let mut c = Conn::open(server)?;
    server.take_write()?;

    let bank = match c.call(&Request::SoundboardCreateBank {
        name: name.to_owned(),
        id,
        by: StudioCaller::Agent,
    })? {
        Response::SoundboardBank { bank } => bank,
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&json!({
        "bank": bank_json(&bank),
        "by": "assistant",
        "undoable": true,
        "note": format!(
            "Created soundboard bank {:?} (id {:?}) as one undoable \"Assistant\" step.",
            bank.name, bank.id
        ),
    })))
}

fn soundboard_configure_pad(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let bank_id = str_arg(args, "bank_id")?;
    let pad_id = str_arg(args, "pad_id")?;
    validate_id("bank", bank_id).map_err(|e| e.to_string())?;
    validate_id("pad", pad_id).map_err(|e| e.to_string())?;

    let slot = opt_u8_range(args, "slot", 0, (MAX_PADS_PER_BANK - 1) as u8)?;
    let label = match opt_str_arg(args, "label")? {
        Some(lbl) => {
            validate_name("pad", lbl).map_err(|e| e.to_string())?;
            Some(lbl.to_owned())
        }
        None => None,
    };
    let tint = match opt_str_arg(args, "tint")? {
        Some(raw) => Some(parse_tint(raw)?),
        None => None,
    };
    let mode = match opt_str_arg(args, "mode")? {
        Some(raw) => Some(parse_play_mode(raw)?),
        None => None,
    };
    let trim_start_ms = opt_u64_arg(args, "trim_start_ms")?;
    let trim_end_ms = opt_u64_arg(args, "trim_end_ms")?;
    if trim_end_ms == Some(0) {
        return Err("The argument \"trim_end_ms\" must be at least 1 ms.".into());
    }
    if let (Some(start), Some(end)) = (trim_start_ms, trim_end_ms)
        && start >= end
    {
        return Err(format!(
            "Invalid trim range: trim_start_ms ({start}) must be less than trim_end_ms ({end})."
        ));
    }

    let fade_in_ms = opt_u64_max(args, "fade_in_ms", MAX_FADE_MS)?;
    let fade_out_ms = opt_u64_max(args, "fade_out_ms", MAX_FADE_MS)?;
    let normalize = opt_bool_arg(args, "normalize")?;
    let gain_db = opt_f32_arg(args, "gain_db")?;
    let send_to_virtual_source = opt_bool_arg(args, "send_to_virtual_source")?;
    if send_to_virtual_source == Some(true) {
        return Err(
            "The pad was not changed: the assistant cannot turn on routing to the Norse Voice Mix \
             virtual source. Ask the person to do it in Norse Voice instead."
                .to_owned(),
        );
    }
    let cue_only = opt_bool_arg(args, "cue_only")?;
    let raw_audio_path = opt_str_arg(args, "audio_path")?;
    let link_only = opt_bool_arg(args, "link_only")?.unwrap_or(false);

    if link_only && raw_audio_path.is_none() {
        return Err(
            "The argument \"link_only\" may only be set when \"audio_path\" is given.".into(),
        );
    }

    let has_any_change = slot.is_some()
        || label.is_some()
        || tint.is_some()
        || mode.is_some()
        || trim_start_ms.is_some()
        || trim_end_ms.is_some()
        || fade_in_ms.is_some()
        || fade_out_ms.is_some()
        || normalize.is_some()
        || gain_db.is_some()
        || send_to_virtual_source.is_some()
        || cue_only.is_some()
        || raw_audio_path.is_some();
    if !has_any_change {
        return Err(
            "Pass at least one pad setting (for example audio_path, label, mode, gain_db, or \
             slot) to configure."
                .into(),
        );
    }

    let validated_audio_path = match raw_audio_path {
        Some(raw) => Some(resolve_home_audio_path(server, raw)?),
        None => None,
    };

    let mut c = Conn::open(server)?;
    let banks = match c.call(&Request::SoundboardList {
        bank_id: Some(bank_id.to_owned()),
    })? {
        Response::SoundboardList { banks, .. } => banks,
        other => return Err(unexpected(&other)),
    };
    let Some(bank) = banks.iter().find(|b| b.id == bank_id) else {
        return Err(format!("Soundboard bank {bank_id:?} was not found."));
    };
    let existing_pad = bank.pads.iter().find(|p| p.id == pad_id);

    if existing_pad.is_none() && validated_audio_path.is_none() {
        return Err(format!(
            "Pad {pad_id:?} does not exist in bank {bank_id:?}; provide \"audio_path\" (a \
             non-hidden audio file inside $HOME) to create it."
        ));
    }

    if let Some(pad) = existing_pad {
        let eff_start = trim_start_ms.unwrap_or(pad.trim_start_ms);
        let eff_end = trim_end_ms.or(pad.trim_end_ms);
        if let Some(end) = eff_end
            && eff_start >= end
        {
            return Err(format!(
                "Invalid trim range: trim_start_ms ({eff_start}) must be less than trim_end_ms ({end})."
            ));
        }
    }

    if let Some(target_db) = gain_db {
        let current_db = existing_pad.map_or(0.0, |p| p.gain_db);
        limits::check_soundboard_gain_step(
            "Pad gain",
            current_db,
            target_db,
            MIN_MANUAL_GAIN_DB,
            MAX_MANUAL_GAIN_DB,
        )?;
    }

    server.take_write()?;

    let (resp_bank_id, pad) = match c.call(&Request::SoundboardConfigurePad {
        bank_id: bank_id.to_owned(),
        pad_id: pad_id.to_owned(),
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
        audio_path: validated_audio_path,
        link_only,
        by: StudioCaller::Agent,
    })? {
        Response::SoundboardPad { bank_id, pad } => (bank_id, pad),
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&json!({
        "bank_id": resp_bank_id,
        "pad": pad,
        "by": "assistant",
        "undoable": true,
        "note": format!(
            "Configured soundboard pad {:?} in bank {:?} as one undoable \"Assistant\" step.",
            pad.id, resp_bank_id
        ),
    })))
}

fn soundboard_play(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let pad_id = str_arg(args, "pad_id")?;
    validate_id("pad", pad_id).map_err(|e| e.to_string())?;
    let bank_id = match opt_str_arg(args, "bank_id")? {
        Some(id) => {
            validate_id("bank", id).map_err(|e| e.to_string())?;
            Some(id.to_owned())
        }
        None => None,
    };
    let cue_only = opt_bool_arg(args, "cue_only")?.unwrap_or(false);

    let mut c = Conn::open(server)?;
    let sb_status = fetch_soundboard_status(&mut c)?;
    if !sb_status.available {
        return Err(format!(
            "Soundboard playback was not started: {}. The assistant cannot switch the soundboard \
             back on: ask the person to fix the cause and press \"Try again\" in the Soundboard \
             tab, or run `norse-voice-ctl soundboard retry`.",
            sb_status
                .reason
                .as_deref()
                .unwrap_or("the soundboard audio feature is currently disabled")
        ));
    }

    ensure_soundboard_unlocked(&mut c, &sb_status, "Soundboard playback was not started")?;

    server.take_soundboard_play()?;

    let status = match c.call(&Request::SoundboardPlay {
        bank_id,
        pad_id: pad_id.to_owned(),
        cue_only,
        by: StudioCaller::Agent,
    })? {
        Response::SoundboardStatus { status } => status,
        other => return Err(unexpected(&other)),
    };

    let note = if status.active_pads.iter().any(|p| p.pad_id == pad_id) {
        format!("Triggered soundboard pad {pad_id:?}.")
    } else {
        format!("Toggled soundboard pad {pad_id:?} off.")
    };
    Ok(ok_json(&soundboard_status_json(&status, &note)))
}

fn soundboard_stop(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let pad_id = str_arg(args, "pad_id")?;
    validate_id("pad", pad_id).map_err(|e| e.to_string())?;
    let fade_ms = opt_u64_max(args, "fade_ms", MAX_FADE_MS)?;

    // Stopping soundboard playback is ALWAYS allowed (no recording lock, virtual-source lock, or
    // rate limit check).
    let mut c = Conn::open(server)?;
    let status = match c.call(&Request::SoundboardStop {
        pad_id: pad_id.to_owned(),
        fade_ms,
        by: StudioCaller::Agent,
    })? {
        Response::SoundboardStatus { status } => status,
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&soundboard_status_json(
        &status,
        &format!("Stopped soundboard pad {pad_id:?}."),
    )))
}

fn soundboard_stop_all(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let fade_ms = opt_u64_max(args, "fade_ms", MAX_FADE_MS)?;

    // Stopping all soundboard playback is ALWAYS allowed (no recording lock, virtual-source lock,
    // or rate limit check).
    let mut c = Conn::open(server)?;
    let status = match c.call(&Request::SoundboardStopAll {
        fade_ms,
        by: StudioCaller::Agent,
    })? {
        Response::SoundboardStatus { status } => status,
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&soundboard_status_json(
        &status,
        "Stopped all soundboard playback.",
    )))
}

fn soundboard_set_level(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let gain_db = opt_f32_arg(args, "gain_db")?;
    let mute = opt_bool_arg(args, "mute")?;
    let duck = opt_bool_arg(args, "duck")?;
    let cue_only = opt_bool_arg(args, "cue_only")?;
    let send_to_virtual_source = opt_bool_arg(args, "send_to_virtual_source")?;

    if gain_db.is_none()
        && mute.is_none()
        && duck.is_none()
        && cue_only.is_none()
        && send_to_virtual_source.is_none()
    {
        return Err(
            "Pass at least one of \"gain_db\", \"mute\", \"duck\", \"cue_only\", or \
             \"send_to_virtual_source\"."
                .into(),
        );
    }

    let mut c = Conn::open(server)?;
    let sb_status = fetch_soundboard_status(&mut c)?;
    ensure_soundboard_unlocked(&mut c, &sb_status, "Soundboard level was not changed")?;

    if send_to_virtual_source == Some(true) && !sb_status.send_to_virtual_source {
        return Err(
            "Soundboard level was not changed: MCP clients cannot enable routing to the Norse \
             Voice Mix virtual source. Ask the person to enable virtual-source routing in Norse \
             Voice instead."
                .to_owned(),
        );
    }

    if let Some(target_db) = gain_db {
        limits::check_soundboard_gain_step(
            "Soundboard master gain",
            sb_status.gain_db,
            target_db,
            MIN_BUS_GAIN_DB,
            MAX_BUS_GAIN_DB,
        )?;
    }

    server.take_write()?;

    let status = match c.call(&Request::SoundboardSetLevel {
        gain_db,
        mute,
        duck,
        cue_only,
        send_to_virtual_source,
    })? {
        Response::SoundboardStatus { status } => status,
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&soundboard_status_json(
        &status,
        &format!(
            "Updated soundboard master bus level (assistant action; gain {:.1} dB, mute={}, duck={}, cue_only={}).",
            status.gain_db, status.mute, status.duck, status.cue_only
        ),
    )))
}

fn soundboard_undo(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let sb_status = fetch_soundboard_status(&mut c)?;
    ensure_soundboard_unlocked(&mut c, &sb_status, "Soundboard undo was not performed")?;

    server.take_write()?;

    let (banks, status) = match c.call(&Request::SoundboardUndo {
        by: StudioCaller::Agent,
    })? {
        Response::SoundboardList { banks, status } => (banks, status),
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&json!({
        "bank_count": banks.len(),
        "banks": banks.iter().map(bank_json).collect::<Vec<_>>(),
        "status": soundboard_status_value(&status),
        "by": "assistant",
        "note": "Undid the assistant's latest soundboard change.",
    })))
}

// -------------------------------------------------------------------------------------------------
// Library, folder import and bank folders (W2-C)
// -------------------------------------------------------------------------------------------------

fn opt_text_arg(args: &Args, name: &str) -> Result<Option<String>, String> {
    Ok(opt_str_arg(args, name)?.map(str::to_owned))
}

fn opt_tags_arg(args: &Args, name: &str) -> Result<Option<Vec<String>>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("The argument {name:?} must be a list of strings."))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(format!("The argument {name:?} must be a list of strings.")),
    }
}

/// The info fields of a call, checked here so a bad value is refused before the service is asked.
fn clip_info_patch(args: &Args) -> Result<SoundboardClipInfoPatch, String> {
    let patch = SoundboardClipInfoPatch {
        license: opt_text_arg(args, "license")?,
        author: opt_text_arg(args, "author")?,
        source_url: opt_text_arg(args, "source_url")?,
        tags: opt_tags_arg(args, "tags")?,
    };
    nv_soundboard::ClipInfoPatch {
        license: patch.license.clone(),
        author: patch.author.clone(),
        source_url: patch.source_url.clone(),
        tags: patch.tags.clone(),
    }
    .cleaned()
    .map_err(|e| e.to_string())?;
    Ok(patch)
}

fn home_for(server: &NorseVoiceMcp) -> Result<PathBuf, String> {
    match server.home_dir() {
        Some(h) => Ok(h.to_path_buf()),
        None => std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| "Cannot use a soundboard folder because HOME is not set.".to_owned()),
    }
}

fn soundboard_import_folder(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let folder = validate_home_folder_path_in(
        &home_for(server)?,
        str_arg(args, "folder")?,
        FolderUse::Existing,
    )?;
    let bank_id = match opt_str_arg(args, "bank_id")? {
        Some(id) => {
            validate_id("bank", id).map_err(|e| e.to_string())?;
            Some(id.to_owned())
        }
        None => None,
    };
    let new_banks = opt_bool_arg(args, "new_banks")?.unwrap_or(false);
    let link_only = opt_bool_arg(args, "link_only")?.unwrap_or(false);
    let max_files = opt_u64_max(args, "max_files", 256)?;
    if max_files == Some(0) {
        return Err("The argument \"max_files\" must be at least 1.".into());
    }
    let info = clip_info_patch(args)?;
    let info = (info != SoundboardClipInfoPatch::default()).then_some(info);

    let mut c = Conn::open(server)?;
    let sb_status = fetch_soundboard_status(&mut c)?;
    ensure_soundboard_unlocked(&mut c, &sb_status, "Sounds were not imported")?;
    server.take_write()?;
    let report = match c.call(&Request::SoundboardImportFolder {
        folder,
        bank_id,
        new_banks,
        link_only,
        max_files: max_files.map(|n| n as u32),
        info,
        by: StudioCaller::Agent,
    })? {
        Response::SoundboardImportReport { report } => report,
        other => return Err(unexpected(&other)),
    };
    let note = format!(
        "Added {} of {} sound(s); {} skipped.{}",
        report.added,
        report.found,
        report.skipped.len() as u32 + report.over_limit,
        if report.added > 0 {
            " One undoable \"Assistant\" step."
        } else {
            ""
        }
    );
    Ok(ok_json(&json!({
        "report": serde_json::to_value(&report).unwrap_or(J::Null),
        "by": "assistant",
        "undoable": report.added > 0,
        "note": note,
    })))
}

fn soundboard_library_list(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let query = opt_text_arg(args, "query")?;
    let tag = opt_text_arg(args, "tag")?;
    let mut c = Conn::open(server)?;
    let clips = match c.call(&Request::SoundboardLibraryList { query, tag })? {
        Response::SoundboardLibrary { clips } => clips,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&json!({
        "clip_count": clips.len(),
        "clips": serde_json::to_value(&clips).unwrap_or(J::Null),
        "note": format!("Listed {} clip(s) in the soundboard library.", clips.len()),
    })))
}

fn soundboard_put_library_clip(
    server: &NorseVoiceMcp,
    args: &Args,
) -> Result<CallToolResult, String> {
    let sha256 = str_arg(args, "sha256")?.trim().to_ascii_lowercase();
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(
            "The argument \"sha256\" must be 64 hexadecimal characters (see soundboard_library_list)."
                .into(),
        );
    }
    let bank_id = match opt_str_arg(args, "bank_id")? {
        Some(id) => {
            validate_id("bank", id).map_err(|e| e.to_string())?;
            Some(id.to_owned())
        }
        None => None,
    };
    let slot = match opt_u64_arg(args, "slot")? {
        Some(s) if s < MAX_PADS_PER_BANK as u64 => Some(s as u8),
        Some(_) => {
            return Err(format!(
                "The argument \"slot\" must be 0 to {}.",
                MAX_PADS_PER_BANK - 1
            ));
        }
        None => None,
    };
    let mut c = Conn::open(server)?;
    let sb_status = fetch_soundboard_status(&mut c)?;
    ensure_soundboard_unlocked(&mut c, &sb_status, "The sound was not put on a pad")?;
    server.take_write()?;
    let (bank_id, pad) = match c.call(&Request::SoundboardPutLibraryClip {
        sha256,
        bank_id,
        slot,
        by: StudioCaller::Agent,
    })? {
        Response::SoundboardPad { bank_id, pad } => (bank_id, pad),
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&json!({
        "bank_id": bank_id,
        "pad": serde_json::to_value(&pad).unwrap_or(J::Null),
        "by": "assistant",
        "undoable": true,
        "note": "Put the sound on a pad as one undoable \"Assistant\" step.",
    })))
}

fn soundboard_list_sound_recipes(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let recipes = match c.call(&Request::SoundboardRecipes)? {
        Response::SoundboardRecipes { recipes } => recipes,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&json!({
        "recipes": serde_json::to_value(&recipes).unwrap_or(J::Null),
        "brightness": { "min": 0, "max": 100, "default": 50 },
        "note": format!(
            "{} recipes. Use soundboard_generate_sound with a recipe id.",
            recipes.len()
        ),
    })))
}

/// The `params` of `soundboard_generate_sound`, checked for type and the general limits (the
/// service checks each recipe's own length limits).
fn synth_params_arg(args: &Args) -> Result<SoundboardSynthParams, String> {
    let Some(raw) = args.get("params").filter(|v| !v.is_null()) else {
        return Ok(SoundboardSynthParams::default());
    };
    let Some(obj) = raw.as_object() else {
        return Err(
            "The argument \"params\" must be an object with length_ms, pitch or brightness.".into(),
        );
    };
    if let Some(k) = obj
        .keys()
        .find(|k| !matches!(k.as_str(), "length_ms" | "pitch" | "brightness"))
    {
        return Err(format!(
            "params has no field {k:?}: use length_ms, pitch and brightness."
        ));
    }
    let length_ms = match obj.get("length_ms").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=10_000).contains(&n) => Some(n as u32),
            _ => {
                return Err(
                    "params.length_ms must be a whole number of milliseconds, at most 10000."
                        .into(),
                );
            }
        },
    };
    let num = |name: &str, lo: f64, hi: f64| -> Result<Option<f32>, String> {
        match obj.get(name).filter(|v| !v.is_null()) {
            None => Ok(None),
            Some(v) => match v
                .as_f64()
                .filter(|x| x.is_finite() && (lo..=hi).contains(x))
            {
                Some(x) => Ok(Some(x as f32)),
                None => Err(format!("params.{name} must be a number from {lo} to {hi}.")),
            },
        }
    };
    Ok(SoundboardSynthParams {
        length_ms,
        pitch: num("pitch", -12.0, 12.0)?,
        brightness: num("brightness", 0.0, 100.0)?,
    })
}

fn soundboard_generate_sound(
    server: &NorseVoiceMcp,
    args: &Args,
) -> Result<CallToolResult, String> {
    let recipe = str_arg(args, "recipe")?.trim().to_owned();
    if recipe.is_empty() || recipe.len() > 64 {
        return Err(
            "The argument \"recipe\" must be a recipe id (see soundboard_list_sound_recipes)."
                .into(),
        );
    }
    let params = synth_params_arg(args)?;
    let bank_id = match opt_str_arg(args, "bank_id")? {
        Some(id) => {
            validate_id("bank", id).map_err(|e| e.to_string())?;
            Some(id.to_owned())
        }
        None => None,
    };
    let slot = match opt_u64_arg(args, "slot")? {
        Some(s) if s < MAX_PADS_PER_BANK as u64 => Some(s as u8),
        Some(_) => {
            return Err(format!(
                "The argument \"slot\" must be 0 to {}.",
                MAX_PADS_PER_BANK - 1
            ));
        }
        None => None,
    };
    let library_only = opt_bool_arg(args, "library_only")?.unwrap_or(false);
    if library_only && (bank_id.is_some() || slot.is_some()) {
        return Err(
            "With library_only the sound goes on no pad: leave out bank_id and slot.".into(),
        );
    }
    let mut c = Conn::open(server)?;
    let sb_status = fetch_soundboard_status(&mut c)?;
    ensure_soundboard_unlocked(&mut c, &sb_status, "No sound was generated")?;
    server.take_write()?;
    let (sound, bank_id, pad) = match c.call(&Request::SoundboardGenerateSound {
        recipe,
        params,
        bank_id,
        slot,
        library_only,
        by: StudioCaller::Agent,
    })? {
        Response::SoundboardGenerated {
            sound,
            bank_id,
            pad,
        } => (sound, bank_id, pad),
        other => return Err(unexpected(&other)),
    };
    let note = if pad.is_some() {
        format!(
            "Made \"{}\" ({} ms) and put it on a pad as one undoable \"Assistant\" step. It is \
             in the library too.",
            sound.title, sound.duration_ms
        )
    } else {
        format!(
            "Made \"{}\" ({} ms) and added it to the library only. Put it on a pad with \
             soundboard_put_library_clip and its sha256.",
            sound.title, sound.duration_ms
        )
    };
    Ok(ok_json(&json!({
        "sound": serde_json::to_value(&sound).unwrap_or(J::Null),
        "bank_id": bank_id,
        "pad": pad.map(|p| serde_json::to_value(&*p).unwrap_or(J::Null)),
        "by": "assistant",
        "undoable": !library_only,
        "note": note,
    })))
}

fn soundboard_set_clip_info(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let sha256 = str_arg(args, "sha256")?.trim().to_ascii_lowercase();
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(
            "The argument \"sha256\" must be 64 hexadecimal characters (see soundboard_library_list)."
                .into(),
        );
    }
    let info = clip_info_patch(args)?;
    if info == SoundboardClipInfoPatch::default() {
        return Err("Give at least one of license, author, source_url or tags.".into());
    }
    let mut c = Conn::open(server)?;
    let sb_status = fetch_soundboard_status(&mut c)?;
    ensure_soundboard_unlocked(&mut c, &sb_status, "The clip info was not changed")?;
    server.take_write()?;
    let clips = match c.call(&Request::SoundboardSetClipInfo {
        sha256,
        info,
        by: StudioCaller::Agent,
    })? {
        Response::SoundboardLibrary { clips } => clips,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&json!({
        "clips": serde_json::to_value(&clips).unwrap_or(J::Null),
        "by": "assistant",
        "undoable": true,
        "note": "Changed the clip info as one undoable \"Assistant\" step.",
    })))
}

fn soundboard_export_bank(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let bank_id = str_arg(args, "bank_id")?;
    validate_id("bank", bank_id).map_err(|e| e.to_string())?;
    let folder =
        validate_home_folder_path_in(&home_for(server)?, str_arg(args, "folder")?, FolderUse::New)?;
    let mut c = Conn::open(server)?;
    server.take_write()?;
    let export = match c.call(&Request::SoundboardExportBank {
        bank_id: bank_id.to_owned(),
        folder,
        by: StudioCaller::Agent,
    })? {
        Response::SoundboardBankExport { export } => export,
        other => return Err(unexpected(&other)),
    };
    let note = format!(
        "Exported bank {:?}: {} pad(s) and {} sound file(s){}.",
        export.bank_id,
        export.pads,
        export.clips,
        if export.skipped.is_empty() {
            String::new()
        } else {
            format!(", {} pad(s) left out", export.skipped.len())
        }
    );
    Ok(ok_json(&json!({
        "export": serde_json::to_value(&export).unwrap_or(J::Null),
        "note": note,
    })))
}

fn soundboard_import_bank(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let folder = validate_home_folder_path_in(
        &home_for(server)?,
        str_arg(args, "folder")?,
        FolderUse::Existing,
    )?;
    let mut c = Conn::open(server)?;
    let sb_status = fetch_soundboard_status(&mut c)?;
    ensure_soundboard_unlocked(&mut c, &sb_status, "The bank was not imported")?;
    server.take_write()?;
    let report = match c.call(&Request::SoundboardImportBank {
        folder,
        by: StudioCaller::Agent,
    })? {
        Response::SoundboardImportReport { report } => report,
        other => return Err(unexpected(&other)),
    };
    let note = format!(
        "Added {} of {} pad(s) as {} new bank(s); {} skipped.",
        report.added,
        report.found,
        report.banks_created.len(),
        report.skipped.len()
    );
    Ok(ok_json(&json!({
        "report": serde_json::to_value(&report).unwrap_or(J::Null),
        "by": "assistant",
        "undoable": report.added > 0,
        "note": note,
    })))
}

fn soundboard_credits(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let bank_id = match opt_str_arg(args, "bank_id")? {
        Some(id) => {
            validate_id("bank", id).map_err(|e| e.to_string())?;
            Some(id.to_owned())
        }
        None => None,
    };
    let mut c = Conn::open(server)?;
    let credits = match c.call(&Request::SoundboardCredits { bank_id })? {
        Response::SoundboardCredits { credits } => credits,
        other => return Err(unexpected(&other)),
    };
    let note = if credits.credited == 0 {
        "No sound on the board needs credit."
    } else {
        "Copy the text into the video description."
    };
    Ok(ok_json(&json!({
        "credits": serde_json::to_value(&credits).unwrap_or(J::Null),
        "note": note,
    })))
}

/// How a folder path is used.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FolderUse {
    /// The folder must exist.
    Existing,
    /// The folder may be new (export).
    New,
}

/// Validates that `raw` is a folder inside `home` (or, for [`FolderUse::New`], can be made
/// there): no `..`, no hidden `.*` parts before or after symlinks are resolved, and not `$HOME`
/// itself. Returns the resolved absolute path.
pub(crate) fn validate_home_folder_path_in(
    home: &Path,
    raw: &str,
    usage: FolderUse,
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("The argument \"folder\" is empty; give a folder inside $HOME.".into());
    }
    if trimmed.contains('\0') {
        return Err("Folder path contains an invalid null byte.".into());
    }
    let raw_path = Path::new(trimmed);
    if raw_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(
            "Folder path was refused: '..' parent directory components are not allowed.".into(),
        );
    }
    let candidate = if trimmed == "~" {
        return Err("The folder must be inside $HOME, not $HOME itself.".into());
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        let rest_path = Path::new(rest);
        if rest_path.is_absolute() {
            return Err("Folder path after '~/' must be relative.".into());
        }
        home.join(rest_path)
    } else if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        return Err(
            "Folder path must be an absolute path inside $HOME (or start with '~/').".into(),
        );
    };

    let hidden = || {
        Err::<PathBuf, String>(
            "Folder path was refused: hidden files and directories ('.*') are not allowed. Choose \
             a non-hidden folder inside $HOME."
                .into(),
        )
    };
    let has_hidden = |rel: &Path| {
        rel.components()
            .any(|c| matches!(c, Component::Normal(p) if p.to_string_lossy().starts_with('.')))
    };
    if let Ok(rel) = candidate.strip_prefix(home)
        && has_hidden(rel)
    {
        return hidden();
    }
    let canon_home = fs::canonicalize(home)
        .map_err(|e| format!("Could not resolve home directory {}: {e}.", home.display()))?;
    if let Ok(rel) = candidate.strip_prefix(&canon_home)
        && has_hidden(rel)
    {
        return hidden();
    }

    // Resolve the folder, or for a new folder its nearest existing parent.
    let mut existing = candidate.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    if usage == FolderUse::New {
        while fs::symlink_metadata(&existing).is_err() {
            let Some(name) = existing.file_name().map(std::ffi::OsStr::to_os_string) else {
                return Err("Folder path has no existing parent folder.".into());
            };
            rest.push(name);
            if !existing.pop() {
                return Err("Folder path has no existing parent folder.".into());
            }
        }
    }
    let mut resolved = fs::canonicalize(&existing).map_err(|e| {
        format!("Folder {trimmed:?} could not be accessed: {e}. Check that it exists inside $HOME.")
    })?;
    if !fs::metadata(&resolved).is_ok_and(|m| m.is_dir()) {
        return Err(format!("Path {trimmed:?} is not a folder."));
    }
    for name in rest.into_iter().rev() {
        resolved.push(name);
    }
    let rel = resolved.strip_prefix(&canon_home).map_err(|_| {
        format!(
            "Folder {trimmed:?} was refused: it resolves outside $HOME ({}). Choose a non-hidden \
             folder inside $HOME.",
            canon_home.display()
        )
    })?;
    if rel.as_os_str().is_empty() {
        return Err("The folder must be inside $HOME, not $HOME itself.".into());
    }
    if has_hidden(rel) {
        return hidden();
    }
    Ok(resolved)
}

// -------------------------------------------------------------------------------------------------
// Path safety, argument parsing & JSON helpers
// -------------------------------------------------------------------------------------------------

fn ensure_soundboard_unlocked(
    c: &mut Conn,
    sb_status: &SoundboardStatus,
    what: &str,
) -> Result<(), String> {
    let studio_status = match c.call(&Request::StudioStatus)? {
        Response::StudioStatus { status } => status,
        other => return Err(unexpected(&other)),
    };
    let recording_active = matches!(
        studio_status.state,
        StudioTransportState::Recording
            | StudioTransportState::CountIn
            | StudioTransportState::Paused
    );
    if !sb_status.allow_agent_soundboard && (recording_active || sb_status.virtual_source_active) {
        return Err(soundboard_lock_error(
            what,
            recording_active,
            sb_status.virtual_source_active,
        ));
    }
    Ok(())
}

fn soundboard_lock_error(
    what: &str,
    recording_active: bool,
    virtual_source_active: bool,
) -> String {
    let reason = match (recording_active, virtual_source_active) {
        (true, true) => {
            "a recording is active or paused and the Norse Voice Mix virtual source is active"
        }
        (true, false) => "a recording is currently active or paused",
        (false, true) => "the Norse Voice Mix virtual source is active",
        (false, false) => "soundboard playback is locked",
    };
    format!(
        "{what}: {reason}, and \"Allow the assistant to trigger soundboard clips\" is turned off. \
         Ask the person to enable \"Allow the assistant to trigger soundboard clips\" in Norse \
         Voice, or wait until recording and virtual-source streaming stop."
    )
}

fn fetch_soundboard_status(c: &mut Conn) -> Result<SoundboardStatus, String> {
    match c.call(&Request::SoundboardStatus)? {
        Response::SoundboardStatus { status } => Ok(status),
        other => Err(unexpected(&other)),
    }
}

fn resolve_home_audio_path(server: &NorseVoiceMcp, raw: &str) -> Result<PathBuf, String> {
    let home = match server.home_dir() {
        Some(h) => h.to_path_buf(),
        None => std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                "Cannot configure a soundboard audio clip because HOME is not set.".to_owned()
            })?,
    };
    validate_home_audio_path_in(&home, raw)
}

/// Validates that `raw` points to an existing, non-hidden regular audio file inside `home`,
/// <= 50 MB (`52_428_800` bytes) and <= 15 minutes (`900` s) decodable audio.
///
/// Mirrors [`crate::script::validate_home_script_path_in`]: rejects `..` components, hidden `.*`
/// path segments before and after canonicalization, symlinks escaping `home`, non-regular files,
/// unsupported extensions, oversized files, and clips exceeding 15 minutes.
pub(crate) fn validate_home_audio_path_in(home: &Path, raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("The argument \"audio_path\" is empty; give a path inside $HOME.".into());
    }
    if trimmed.contains('\0') {
        return Err("Audio path contains an invalid null byte.".into());
    }

    let raw_path = Path::new(trimmed);
    if raw_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(
            "Audio path was refused: '..' parent directory components are not allowed. Give a \
             direct path inside $HOME without '..'."
                .into(),
        );
    }

    let candidate = if trimmed == "~" {
        return Err("Audio path must point to a file inside $HOME, not $HOME itself.".into());
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        let rest_path = Path::new(rest);
        if rest_path.is_absolute() {
            return Err("Audio path after '~/' must be relative.".into());
        }
        home.join(rest_path)
    } else if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        return Err(
            "Audio path must be an absolute path inside $HOME (or start with '~/').".into(),
        );
    };

    // Check raw relative components before canonicalization so a symlink named `.hidden` or living
    // under a hidden folder inside `$HOME` is rejected even if it points to a visible file.
    if let Ok(raw_rel) = candidate.strip_prefix(home) {
        reject_hidden_components(raw_rel)?;
    }

    let canon_home = fs::canonicalize(home)
        .map_err(|e| format!("Could not resolve home directory {}: {e}.", home.display()))?;
    if let Ok(raw_rel) = candidate.strip_prefix(&canon_home) {
        reject_hidden_components(raw_rel)?;
    }
    let canon_file = fs::canonicalize(&candidate).map_err(|e| {
        format!(
            "Audio file {trimmed:?} could not be accessed: {e}. Check that it is an existing \
             non-hidden audio file inside $HOME."
        )
    })?;

    let rel = canon_file.strip_prefix(&canon_home).map_err(|_| {
        format!(
            "Audio path {trimmed:?} was refused: it resolves outside $HOME ({}). Choose a \
             non-hidden regular audio file inside $HOME.",
            canon_home.display()
        )
    })?;

    reject_hidden_components(rel)?;

    let meta = fs::metadata(&canon_file)
        .map_err(|e| format!("Could not inspect audio file {trimmed:?}: {e}."))?;
    if !meta.is_file() {
        return Err(format!(
            "Audio path {trimmed:?} was refused: it must be a regular file."
        ));
    }

    if !is_supported_audio_ext(&canon_file) {
        return Err(format!(
            "Audio path {trimmed:?} was refused: unsupported audio extension (supported: .wav, \
             .bwf, .flac, .mp3, .ogg, .opus, .aiff, .aif, .caf, .m4a, .alac)."
        ));
    }

    if meta.len() == 0 {
        return Err(format!(
            "Audio file {trimmed:?} was refused: file is empty."
        ));
    }
    if meta.len() > limits::MAX_SOUNDBOARD_CLIP_BYTES {
        return Err(format!(
            "Audio file {trimmed:?} was refused: size ({} bytes) exceeds the 50 MB ({} bytes) \
             assistant limit. Use a smaller clip (<= 50 MB), or import it directly in Norse Voice.",
            meta.len(),
            limits::MAX_SOUNDBOARD_CLIP_BYTES
        ));
    }

    nv_soundboard::decode_file_with_limits(
        &canon_file,
        DecodeLimits {
            max_file_bytes: limits::MAX_SOUNDBOARD_CLIP_BYTES,
            max_duration_ms: limits::MAX_SOUNDBOARD_CLIP_DURATION_MS,
        },
    )
    .map_err(|e| {
        format!(
            "Audio file {trimmed:?} was refused (must be valid audio <= 50 MB and <= 15 \
             minutes): {e}. Use a shorter valid audio clip (<= 50 MB, <= 15 minutes) or import \
             it directly in Norse Voice."
        )
    })?;

    Ok(canon_file)
}

fn reject_hidden_components(rel: &Path) -> Result<(), String> {
    for comp in rel.components() {
        if let Component::Normal(part) = comp
            && part.to_string_lossy().starts_with('.')
        {
            return Err(
                "Audio path was refused: hidden files and directories ('.*') are not allowed. \
                 Choose or copy the clip to a non-hidden folder inside $HOME."
                    .into(),
            );
        }
    }
    Ok(())
}

fn is_supported_audio_ext(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "wav"
                | "bwf"
                | "flac"
                | "mp3"
                | "ogg"
                | "opus"
                | "aiff"
                | "aif"
                | "caf"
                | "m4a"
                | "alac"
        )
    })
}

fn opt_u8_range(args: &Args, name: &str, min: u8, max: u8) -> Result<Option<u8>, String> {
    let Some(v) = opt_u64_arg(args, name)? else {
        return Ok(None);
    };
    if v < u64::from(min) || v > u64::from(max) {
        return Err(format!(
            "The argument {name:?} must be between {min} and {max} (got {v})."
        ));
    }
    Ok(Some(v as u8))
}

fn opt_u64_max(args: &Args, name: &str, max: u64) -> Result<Option<u64>, String> {
    let Some(v) = opt_u64_arg(args, name)? else {
        return Ok(None);
    };
    if v > max {
        return Err(format!(
            "The argument {name:?} must be at most {max} (got {v})."
        ));
    }
    Ok(Some(v))
}

fn opt_f32_arg(args: &Args, name: &str) -> Result<Option<f32>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Number(n)) => {
            let Some(f) = n.as_f64().filter(|x| x.is_finite()) else {
                return Err(format!("The argument {name:?} must be a finite number."));
            };
            Ok(Some(f as f32))
        }
        Some(_) => Err(format!("The argument {name:?} must be a number.")),
    }
}

fn parse_tint(raw: &str) -> Result<SoundboardPadTint, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "neutral" => Ok(SoundboardPadTint::Neutral),
        "accent" => Ok(SoundboardPadTint::Accent),
        "success" => Ok(SoundboardPadTint::Success),
        "warning" => Ok(SoundboardPadTint::Warning),
        "danger" => Ok(SoundboardPadTint::Danger),
        "muted" => Ok(SoundboardPadTint::Muted),
        _ => Err(format!(
            "Invalid pad tint {raw:?}. Valid tints are: \"neutral\", \"accent\", \"success\", \
             \"warning\", \"danger\", \"muted\"."
        )),
    }
}

fn parse_play_mode(raw: &str) -> Result<SoundboardPlayMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "one-shot" | "oneshot" | "one_shot" => Ok(SoundboardPlayMode::OneShot),
        "toggle" => Ok(SoundboardPlayMode::Toggle),
        "hold" => Ok(SoundboardPlayMode::Hold),
        "loop" => Ok(SoundboardPlayMode::Loop),
        _ => Err(format!(
            "Invalid play mode {raw:?}. Valid modes are: \"one-shot\", \"toggle\", \"hold\", \
             \"loop\"."
        )),
    }
}

fn pad_json(pad: &SoundboardPad) -> J {
    serde_json::to_value(pad).unwrap_or(J::Null)
}

fn bank_json(bank: &SoundboardBank) -> J {
    json!({
        "id": bank.id,
        "name": bank.name,
        "index": bank.index,
        "pad_count": bank.pads.len(),
        "pads": bank.pads.iter().map(pad_json).collect::<Vec<_>>(),
    })
}

fn soundboard_status_value(status: &SoundboardStatus) -> J {
    serde_json::to_value(status).unwrap_or(J::Null)
}

fn soundboard_status_json(status: &SoundboardStatus, note: &str) -> J {
    json!({
        "gain_db": status.gain_db,
        "mute": status.mute,
        "duck": status.duck,
        "cue_only": status.cue_only,
        "send_to_virtual_source": status.send_to_virtual_source,
        "virtual_source_active": status.virtual_source_active,
        "allow_agent_soundboard": status.allow_agent_soundboard,
        "surface_open": status.surface_open,
        "lease_active": status.lease_active,
        "recording_soundboard": status.recording_soundboard,
        "available": status.available,
        "reason": status.reason,
        "active_bank_id": status.active_bank_id,
        "active_pads": status.active_pads,
        "note": note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "nv-mcp-soundboard-unit-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Writes a minimal valid PCM WAV file of `duration_ms` at `sample_rate` Hz (8-bit mono).
    fn write_test_wav(path: &Path, sample_rate: u32, duration_ms: u64) {
        let num_samples = (u64::from(sample_rate) * duration_ms / 1_000).max(1) as u32;
        let data_len = num_samples; // 8-bit mono = 1 byte/sample
        let riff_len = 36u32.saturating_add(data_len);
        let mut buf = Vec::with_capacity(44 + data_len as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_len.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
        buf.extend_from_slice(&1u16.to_le_bytes()); // 1 ch
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes()); // byte rate
        buf.extend_from_slice(&1u16.to_le_bytes()); // block align
        buf.extend_from_slice(&8u16.to_le_bytes()); // 8-bit
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_len.to_le_bytes());
        buf.resize(44 + data_len as usize, 128u8);
        fs::write(path, buf).unwrap();
    }

    #[test]
    fn validates_home_audio_paths_size_duration_hidden_and_symlinks() {
        let root = temp_dir("audio-paths");
        let home = root.join("home");
        let outside = root.join("outside");
        fs::create_dir_all(home.join("clips")).unwrap();
        fs::create_dir_all(home.join(".hidden")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let valid_wav = home.join("clips/stinger.wav");
        let hidden_wav = home.join(".secret.wav");
        let nested_hidden_wav = home.join(".hidden/stinger.wav");
        let outside_wav = outside.join("outside.wav");
        let bad_ext = home.join("clips/not_audio.txt");
        let too_long_wav = home.join("clips/too_long.wav");
        let too_big_wav = home.join("clips/too_big.wav");

        write_test_wav(&valid_wav, 8_000, 100);
        write_test_wav(&hidden_wav, 8_000, 100);
        write_test_wav(&nested_hidden_wav, 8_000, 100);
        write_test_wav(&outside_wav, 8_000, 100);
        fs::write(&bad_ext, "hello").unwrap();
        // 15 min + 1 sec at 1000 Hz 8-bit mono = ~901 KB (< 50 MB, > 15 min)
        write_test_wav(&too_long_wav, 1_000, 901_000);
        // Sparse 50 MiB + 1 byte file (rejected before reading)
        let f = fs::File::create(&too_big_wav).unwrap();
        f.set_len(limits::MAX_SOUNDBOARD_CLIP_BYTES + 1).unwrap();

        assert_eq!(
            validate_home_audio_path_in(&home, valid_wav.to_str().unwrap()).unwrap(),
            fs::canonicalize(&valid_wav).unwrap()
        );
        assert_eq!(
            validate_home_audio_path_in(&home, "~/clips/stinger.wav").unwrap(),
            fs::canonicalize(&valid_wav).unwrap()
        );

        assert!(validate_home_audio_path_in(&home, hidden_wav.to_str().unwrap()).is_err());
        assert!(validate_home_audio_path_in(&home, nested_hidden_wav.to_str().unwrap()).is_err());
        assert!(validate_home_audio_path_in(&home, "~/.secret.wav").is_err());
        assert!(validate_home_audio_path_in(&home, outside_wav.to_str().unwrap()).is_err());
        assert!(validate_home_audio_path_in(&home, "~/clips/../../outside/outside.wav").is_err());
        assert!(validate_home_audio_path_in(&home, "clips/stinger.wav").is_err());
        assert!(validate_home_audio_path_in(&home, bad_ext.to_str().unwrap()).is_err());
        assert!(
            validate_home_audio_path_in(&home, too_long_wav.to_str().unwrap())
                .unwrap_err()
                .contains("15 minutes")
        );
        assert!(
            validate_home_audio_path_in(&home, too_big_wav.to_str().unwrap())
                .unwrap_err()
                .contains("50 MB")
        );

        #[cfg(unix)]
        {
            let escape_link = home.join("escape.wav");
            std::os::unix::fs::symlink(&outside_wav, &escape_link).unwrap();
            assert!(validate_home_audio_path_in(&home, escape_link.to_str().unwrap()).is_err());

            let hidden_link = home.join("alias.wav");
            std::os::unix::fs::symlink(&hidden_wav, &hidden_link).unwrap();
            assert!(validate_home_audio_path_in(&home, hidden_link.to_str().unwrap()).is_err());

            // Symlinked $HOME with hidden dir symlink pointing to visible file must fail.
            let real_home = root.join("real_home");
            let home_link = root.join("home_link");
            fs::create_dir_all(real_home.join("visible")).unwrap();
            fs::create_dir_all(real_home.join(".secret_dir")).unwrap();
            let real_visible = real_home.join("visible/clip.wav");
            write_test_wav(&real_visible, 8_000, 100);
            let hidden_dir_symlink = real_home.join(".secret_dir/alias.wav");
            std::os::unix::fs::symlink(&real_visible, &hidden_dir_symlink).unwrap();
            std::os::unix::fs::symlink(&real_home, &home_link).unwrap();

            assert!(
                validate_home_audio_path_in(&home_link, hidden_dir_symlink.to_str().unwrap())
                    .is_err()
            );
            assert!(
                validate_home_audio_path_in(
                    &home_link,
                    &format!("{}/.secret_dir/alias.wav", home_link.display())
                )
                .is_err()
            );
            assert_eq!(
                validate_home_audio_path_in(&home_link, "~/visible/clip.wav").unwrap(),
                fs::canonicalize(&real_visible).unwrap()
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_tints_and_play_modes() {
        assert_eq!(parse_tint("accent").unwrap(), SoundboardPadTint::Accent);
        assert_eq!(parse_tint("DANGER").unwrap(), SoundboardPadTint::Danger);
        assert!(parse_tint("neon").is_err());

        assert_eq!(
            parse_play_mode("one-shot").unwrap(),
            SoundboardPlayMode::OneShot
        );
        assert_eq!(
            parse_play_mode("TOGGLE").unwrap(),
            SoundboardPlayMode::Toggle
        );
        assert_eq!(parse_play_mode("hold").unwrap(), SoundboardPlayMode::Hold);
        assert_eq!(parse_play_mode("loop").unwrap(), SoundboardPlayMode::Loop);
        assert!(parse_play_mode("repeat").is_err());
    }
}
