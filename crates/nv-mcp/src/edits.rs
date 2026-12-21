//! Recording Studio takes, waveforms, and non-destructive edit-list MCP tools (Part 3, D17.16, D17.17, D17.29).

use crate::NorseVoiceMcp;
use crate::limits;
use crate::studio::{opt_str_arg, parse_time_secs};
use crate::tools::{Args, Conn, missing, ok_json, read_only, str_arg, tool, unexpected, write};
use nv_ipc::{
    Request, Response, StudioCaller, StudioEditApplied, StudioEditOp, StudioEditState,
    StudioEditStep, StudioMarkerKind, StudioNewMarker, StudioPart, StudioSilenceFill,
    StudioTakeDetail, StudioTakeSummary, StudioTransportState, WaveformBin,
};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Map, Value as J, json};

const DEFAULT_WAVEFORM_POINTS: u32 = 200;

/// Part 3 takes, waveform, and non-destructive editing tools.
pub(crate) fn tool_list() -> Vec<Tool> {
    vec![
        tool(
            "list_takes",
            "List recorded takes in the studio recordings folder with id, name, date, raw and \
             edited duration, tracks, state, marker count, pause count, and edit-list version.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "get_take",
            "Read full details of one take: summary, tracks, markers (with id, frame, and \
             seconds), pauses, non-destructive edit state (version, cuts, silences, shifts, \
             parts, and gains: level changes such as -10 dB from reduce_breaths or fix_pops, \
             track null means every track), line takes, room tone status, and early_speech when someone spoke during \
             the count-in, which is recorded but cut (ask the person, then restore_cut with its \
             cut_id keeps it).",
            json!({
                "type": "object",
                "properties": {
                    "take": {
                        "type": "string",
                        "description": "Take id from list_takes."
                    }
                },
                "required": ["take"]
            }),
            read_only(),
        ),
        tool(
            "get_waveform",
            "Read downsampled waveform bins (min, max, rms) for one track of a take from its \
             peak pyramid or WAV. Supports \"from\"/\"to\" in seconds or \"hh:mm:ss.mmm\" (or \
             \"from_frame\"/\"to_frame\"), and caps \"points\" at 2000. While the service \
             builds a missing overview again (older or crashed takes), a long range returns no \
             bins and \"rebuilding\": true; ask again in a few seconds. While the take is \
             being recorded the overview is up to a second behind the audio: \"growing\": \
             true, and the end of the range may have no bins yet.",
            json!({
                "type": "object",
                "properties": {
                    "take": {
                        "type": "string",
                        "description": "Take id from list_takes."
                    },
                    "track": {
                        "type": "string",
                        "description": "Track name from get_take (for example \"PodMic USB\", \"TX1\", or \"Mix\")."
                    },
                    "from": {
                        "type": ["number", "string"],
                        "description": "Start time in seconds or \"hh:mm:ss.mmm\" (defaults to 0)."
                    },
                    "to": {
                        "type": ["number", "string"],
                        "description": "End time in seconds or \"hh:mm:ss.mmm\" (defaults to end of take)."
                    },
                    "from_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw start frame (alternative to \"from\")."
                    },
                    "to_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw end frame (alternative to \"to\")."
                    },
                    "points": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 2000,
                        "description": "Requested number of waveform points (default 200, capped at 2000)."
                    }
                },
                "required": ["take", "track"]
            }),
            read_only(),
        ),
        tool(
            "edit_history",
            "Read the non-destructive edit history and current edit state for a take: version, \
             undo cursor, steps (with id, author \"you\"/\"assistant\", label, time), and active \
             cuts, silences, shifts, parts, and gains (level changes).",
            json!({
                "type": "object",
                "properties": {
                    "take": {
                        "type": "string",
                        "description": "Take id from list_takes."
                    }
                },
                "required": ["take"]
            }),
            read_only(),
        ),
        tool(
            "remove_marker",
            "Remove a marker from a stopped take by marker id (from get_take). Blocked while \
             recording or paused on that take.",
            json!({
                "type": "object",
                "properties": {
                    "take": {
                        "type": "string",
                        "description": "Take id of a stopped take."
                    },
                    "id": {
                        "type": "string",
                        "description": "Marker id from get_take (for example \"m1\")."
                    }
                },
                "required": ["take", "id"]
            }),
            write(),
        ),
        tool(
            "cut",
            "Non-destructively cut a time range [from, to) across all tracks in a stopped take as \
             one undoable assistant step. Raw audio files are never modified.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "from": {
                        "type": ["number", "string"],
                        "description": "Start time in seconds or \"hh:mm:ss.mmm\"."
                    },
                    "to": {
                        "type": ["number", "string"],
                        "description": "End time in seconds or \"hh:mm:ss.mmm\"."
                    },
                    "from_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw start frame (alternative to \"from\")."
                    },
                    "to_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw end frame (alternative to \"to\")."
                    },
                    "why": {
                        "type": "string",
                        "description": "Optional reason tag (for example \"retake\", \"pace\", or \"silence-agent\")."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version from get_take/edit_history to reject concurrent edits."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "cut_before_playhead",
            "Non-destructively cut everything from the start of a take up to the given position \
             ([0, at)) across all tracks as one undoable assistant step. Raw audio files are never \
             modified.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped or paused take." },
                    "at": {
                        "type": ["number", "string"],
                        "description": "Playhead position in seconds or \"hh:mm:ss.mmm\" (everything before it is cut)."
                    },
                    "at_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw frame position (alternative to \"at\")."
                    },
                    "why": {
                        "type": "string",
                        "description": "Optional reason tag (defaults to \"trim-start\")."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version from get_take/edit_history to reject concurrent edits."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "cut_after_playhead",
            "Non-destructively cut everything from the given position to the end of a take \
             ([at, end)) across all tracks as one undoable assistant step. Raw audio files are never \
             modified.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped or paused take." },
                    "at": {
                        "type": ["number", "string"],
                        "description": "Playhead position in seconds or \"hh:mm:ss.mmm\" (everything after it is cut)."
                    },
                    "at_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw frame position (alternative to \"at\")."
                    },
                    "why": {
                        "type": "string",
                        "description": "Optional reason tag (defaults to \"trim-end\")."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version from get_take/edit_history to reject concurrent edits."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "split_at",
            "Set a split point on every track of a stopped take at one position (like a blade in \
             a video editor), as one undoable assistant step. Split points show in get_take as \
             markers with kind \"split\"; delete_piece removes the piece between two of them. \
             Nothing is cut and no audio file is changed.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "at": {
                        "type": ["number", "string"],
                        "description": "Where to split, in seconds or \"hh:mm:ss.mmm\"."
                    },
                    "at_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw frame position (alternative to \"at\")."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version from get_take/edit_history to reject concurrent edits."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "delete_piece",
            "Delete the piece between the split points around a position (the take's start and \
             end count as split points) across all tracks, and close the gap: in Edited the rest \
             moves up, as a ripple delete. Non-destructive and one undoable assistant step; raw \
             audio files are never modified. The take needs at least one split point (split_at); \
             for any other range use cut.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "at": {
                        "type": ["number", "string"],
                        "description": "A position inside the piece to delete, in seconds or \"hh:mm:ss.mmm\"."
                    },
                    "at_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw frame position (alternative to \"at\")."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version from get_take/edit_history to reject concurrent edits."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "clear_take",
            "Clear a whole stopped take: cut everything in Edited as one undoable assistant step, \
             the same as \"Clear everything\" in the app. Nothing is deleted from disk; \
             undo_assistant_edit or Original brings it back. The take itself stays (the assistant \
             can never delete takes).",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version from get_take/edit_history to reject concurrent edits."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "restore_cut",
            "Restore a previously cut section in a stopped take, either by cut id (from get_take) \
             or by time/frame range [from, to), as one undoable assistant step.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "id": {
                        "type": "string",
                        "description": "Cut id from get_take (for example \"c1\")."
                    },
                    "from": {
                        "type": ["number", "string"],
                        "description": "Range start in seconds or \"hh:mm:ss.mmm\" (when restoring by range instead of id)."
                    },
                    "to": {
                        "type": ["number", "string"],
                        "description": "Range end in seconds or \"hh:mm:ss.mmm\" (when restoring by range instead of id)."
                    },
                    "from_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw start frame for range restore."
                    },
                    "to_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw end frame for range restore."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version for optimistic concurrency."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "split_part",
            "Insert a named part/chapter boundary at a position in a stopped take as one undoable \
             assistant step (useful for per-part export).",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "at": {
                        "type": ["number", "string"],
                        "description": "Boundary time in seconds or \"hh:mm:ss.mmm\"."
                    },
                    "at_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw frame position (alternative to \"at\")."
                    },
                    "name": {
                        "type": "string",
                        "description": "Optional part name (defaults to \"Part\")."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version for optimistic concurrency."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "rename_take",
            "Give a take a new display name. Non-destructive: only the name in take.toml \
             changes; the take id (its folder), the audio files and the edits stay as they \
             are. Refused for the take that is being recorded.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id from list_takes." },
                    "name": {
                        "type": "string",
                        "description": "New name (1 to 120 characters, no control characters)."
                    }
                },
                "required": ["take", "name"]
            }),
            write(),
        ),
        tool(
            "rename_part",
            "Rename an existing part boundary (or name the initial part at frame 0) in a stopped \
             take as one undoable assistant step.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "id": {
                        "type": ["string", "integer"],
                        "description": "Current part name, frame number, or \"p1\"/\"p2\" index from get_take."
                    },
                    "at": {
                        "type": ["number", "string"],
                        "description": "Part boundary time in seconds or \"hh:mm:ss.mmm\" (alternative to \"id\")."
                    },
                    "at_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw frame of the part boundary (alternative to \"id\"/\"at\")."
                    },
                    "name": {
                        "type": "string",
                        "description": "New part name."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version for optimistic concurrency."
                    }
                },
                "required": ["take", "name"]
            }),
            write(),
        ),
        tool(
            "list_chapters",
            "List chapters in a take with raw and edited playback times and YouTube-ready \
             timestamps (read-only).",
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
            "add_chapter",
            "Add a named chapter boundary at a position in a stopped take, or with from_script one \
             per heading of the script it was recorded with, as one undoable assistant step.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "from_script": {
                        "type": "boolean",
                        "description": "Add a chapter where each heading of the script starts (script_parts in get_take) instead of one at a position. Only while the take has no chapters."
                    },
                    "at": {
                        "type": ["number", "string"],
                        "description": "Chapter start time in seconds or \"hh:mm:ss.mmm\"."
                    },
                    "at_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw frame position (alternative to \"at\")."
                    },
                    "name": {
                        "type": "string",
                        "description": "Optional chapter title (defaults to \"Chapter N\")."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version for optimistic concurrency."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "rename_chapter",
            "Rename an existing chapter (or name the initial chapter at frame 0) in a stopped \
             take as one undoable assistant step.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "id": {
                        "type": ["string", "integer"],
                        "description": "Current chapter name, frame number, or \"c1\"/\"p1\" index from list_chapters."
                    },
                    "at": {
                        "type": ["number", "string"],
                        "description": "Chapter boundary time in seconds or \"hh:mm:ss.mmm\" (alternative to \"id\")."
                    },
                    "at_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw frame of the chapter boundary (alternative to \"id\"/\"at\")."
                    },
                    "name": {
                        "type": "string",
                        "description": "New chapter title."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version for optimistic concurrency."
                    }
                },
                "required": ["take", "name"]
            }),
            write(),
        ),
        tool(
            "move_chapter",
            "Move an existing non-zero chapter boundary to a new position in a stopped take as \
             one undoable assistant step.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "id": {
                        "type": ["string", "integer"],
                        "description": "Current chapter name, frame number, or \"c1\"/\"p1\" index from list_chapters."
                    },
                    "from": {
                        "type": ["number", "string"],
                        "description": "Current boundary time in seconds or \"hh:mm:ss.mmm\" (alternative to \"id\")."
                    },
                    "from_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Current raw frame of the chapter boundary (alternative to \"id\"/\"from\")."
                    },
                    "to": {
                        "type": ["number", "string"],
                        "description": "New boundary time in seconds or \"hh:mm:ss.mmm\"."
                    },
                    "to_frame": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "New raw frame position (alternative to \"to\")."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version for optimistic concurrency."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "remove_chapter",
            "Remove a chapter boundary from a stopped take as one undoable assistant step.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "id": {
                        "type": ["string", "integer"],
                        "description": "Chapter name, frame number, or \"c1\"/\"p1\" index from list_chapters."
                    },
                    "at": {
                        "type": ["number", "string"],
                        "description": "Chapter boundary time in seconds or \"hh:mm:ss.mmm\" (alternative to \"id\")."
                    },
                    "at_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw frame of the chapter boundary (alternative to \"id\"/\"at\")."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version for optimistic concurrency."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "silence_range",
            "Silence a single track over [from, to) without shifting timeline duration, as one \
             undoable assistant step.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "track": {
                        "type": "string",
                        "description": "Track name from get_take (for example \"TX2\" or \"Mix\")."
                    },
                    "from": {
                        "type": ["number", "string"],
                        "description": "Start time in seconds or \"hh:mm:ss.mmm\"."
                    },
                    "to": {
                        "type": ["number", "string"],
                        "description": "End time in seconds or \"hh:mm:ss.mmm\"."
                    },
                    "from_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw start frame (alternative to \"from\")."
                    },
                    "to_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw end frame (alternative to \"to\")."
                    },
                    "fill": {
                        "type": "string",
                        "enum": ["digital", "room-tone"],
                        "description": "Silence fill mode: \"digital\" (default) or \"room-tone\"."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version for optimistic concurrency."
                    }
                },
                "required": ["take", "track"]
            }),
            write(),
        ),
        tool(
            "shift_track",
            "Shift one track in time relative to the other tracks by \"samples\" (or \"ms\") as \
             one undoable assistant step. Pass 0 to clear the shift.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "track": {
                        "type": "string",
                        "description": "Track name from get_take."
                    },
                    "samples": {
                        "type": "integer",
                        "description": "Signed offset in samples (positive shifts the track later; 0 clears the shift)."
                    },
                    "ms": {
                        "type": "number",
                        "description": "Signed offset in milliseconds (alternative to \"samples\")."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version for optimistic concurrency."
                    }
                },
                "required": ["take", "track"]
            }),
            write(),
        ),
        tool(
            "edit_batch",
            "Apply up to 200 non-destructive edit operations (cut, restore, restore-range, split, \
             remove-part, rename-part, silence, remove-silence, shift) atomically as ONE \
             undoable assistant step (D17.17).",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "label": {
                        "type": "string",
                        "description": "Human-readable label shown in the edit history."
                    },
                    "ops": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 200,
                        "description": "Ordered list of 1 to 200 edit operation objects, each with an \"op\" field (\"cut\", \"restore\", \"restore-range\", \"split\", \"remove-part\", \"rename-part\", \"silence\", \"remove-silence\", or \"shift\").",
                        "items": { "type": "object" }
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version for optimistic concurrency."
                    }
                },
                "required": ["take", "label", "ops"]
            }),
            write(),
        ),
        tool(
            "undo_assistant_edit",
            "Undo the assistant's latest edit step on a take if it is at the top of the edit \
             history. Refuses if the latest step was made by the person.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version for optimistic concurrency."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
    ]
}

/// Dispatches a Part 3 take/waveform/edit tool call, returning `None` if `name` belongs elsewhere.
pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    args: &Args,
) -> Option<Result<CallToolResult, String>> {
    match name {
        "list_takes" => Some(list_takes(server)),
        "get_take" => Some(get_take(server, args)),
        "get_waveform" => Some(get_waveform(server, args)),
        "edit_history" => Some(edit_history(server, args)),
        "remove_marker" => Some(remove_marker(server, args)),
        "cut" => Some(cut(server, args)),
        "cut_before_playhead" => Some(cut_edge_from_playhead(server, args, true)),
        "cut_after_playhead" => Some(cut_edge_from_playhead(server, args, false)),
        "restore_cut" => Some(restore_cut(server, args)),
        "split_at" => Some(split_at(server, args)),
        "delete_piece" => Some(delete_piece(server, args)),
        "clear_take" => Some(clear_take(server, args)),
        "split_part" => Some(split_part(server, args)),
        "rename_part" => Some(rename_part(server, args)),
        "rename_take" => Some(rename_take(server, args)),
        "list_chapters" => Some(list_chapters(server, args)),
        "add_chapter" => Some(add_chapter(server, args)),
        "rename_chapter" => Some(rename_chapter(server, args)),
        "move_chapter" => Some(move_chapter(server, args)),
        "remove_chapter" => Some(remove_chapter(server, args)),
        "silence_range" => Some(silence_range(server, args)),
        "shift_track" => Some(shift_track(server, args)),
        "edit_batch" => Some(edit_batch(server, args)),
        "undo_assistant_edit" => Some(undo_assistant_edit(server, args)),
        _ => None,
    }
}

// -------------------------------------------------------------------------------------------------
// Read tools
// -------------------------------------------------------------------------------------------------

fn list_takes(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let takes = match c.call(&Request::StudioListTakes)? {
        Response::StudioTakes { takes } => takes,
        other => return Err(unexpected(&other)),
    };
    let rendered: Vec<J> = takes.iter().map(take_summary_json).collect();
    let note = if rendered.is_empty() {
        "No recorded takes were found in the studio recordings folder."
    } else {
        "Call get_take with a take \"id\" to see tracks, markers, parts, and edit state."
    };
    Ok(ok_json(&json!({
        "takes": rendered,
        "note": note,
    })))
}

fn get_take(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let mut c = Conn::open(server)?;
    let detail = fetch_take_detail(&mut c, take)?;
    Ok(ok_json(&take_detail_json(
        &detail,
        "Read take details, markers, pauses, and non-destructive edit state.",
    )))
}

fn get_waveform(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let track = str_arg(args, "track")?;
    let (points, was_capped) = match args.get("points") {
        None | Some(J::Null) => (DEFAULT_WAVEFORM_POINTS, false),
        Some(J::Number(n)) => {
            let v = n
                .as_u64()
                .ok_or_else(|| "The argument \"points\" must be a whole number >= 1.".to_owned())?;
            limits::cap_waveform_points(v)?
        }
        Some(_) => return Err("The argument \"points\" must be a whole number >= 1.".into()),
    };

    check_no_conflicting_pos(args, "from", "from_frame")?;
    check_no_conflicting_pos(args, "to", "to_frame")?;

    let mut c = Conn::open(server)?;
    let detail = fetch_take_detail(&mut c, take)?;
    ensure_track_exists(&detail, track)?;
    let rate = detail.summary.rate;
    let live = match c.call(&Request::StudioStatus)? {
        Response::StudioStatus { status } => {
            status.take_id.as_deref() == Some(take)
                && matches!(
                    status.state,
                    StudioTransportState::Recording
                        | StudioTransportState::CountIn
                        | StudioTransportState::Paused
                )
        }
        other => return Err(unexpected(&other)),
    };

    let from_frame = if has_arg(args, "from") || has_arg(args, "from_frame") {
        resolve_pos(args, "from", "from_frame", rate)?
    } else {
        0
    };
    let to_frame = if has_arg(args, "to") || has_arg(args, "to_frame") {
        resolve_pos(args, "to", "to_frame", rate)?
    } else {
        detail.summary.frames
    };

    if detail.summary.frames > 0 && from_frame >= to_frame {
        return Err("The start position (from) must be earlier than the end position (to).".into());
    }
    if from_frame > to_frame {
        return Err("The start position (from) must not be after the end position (to).".into());
    }

    let (resp_take, resp_track, resp_from, resp_to, bins) =
        match c.call(&Request::StudioGetWaveform {
            take: take.to_owned(),
            track: track.to_owned(),
            from_frame,
            to_frame,
            points,
        })? {
            Response::StudioWaveform {
                take,
                track,
                from_frame,
                to_frame,
                bins,
            } => (take, track, from_frame, to_frame, bins),
            other => return Err(unexpected(&other)),
        };

    let (rebuilding, growing) = waveform_state(
        bins.is_empty(),
        resp_from,
        resp_to,
        detail.summary.frames,
        live,
    );
    let note = if rebuilding {
        format!(
            "The waveform overview for track {resp_track:?} is being built again in the \
             background (it was missing, cut off by a crash, or shorter than the audio). No bins \
             yet: call get_waveform again in a few seconds."
        )
    } else if growing {
        format!(
            "The take is being recorded, so track {resp_track:?} keeps growing and its overview \
             is up to a second behind the audio. Read {} waveform bins up to {:.3} s.",
            bins.len(),
            frames_to_secs(resp_to, rate).unwrap_or(0.0)
        )
    } else if was_capped {
        format!(
            "Read {} waveform bins (requested points capped at {}).",
            bins.len(),
            limits::MAX_WAVEFORM_POINTS
        )
    } else {
        format!(
            "Read {} waveform bins for track {:?}.",
            bins.len(),
            resp_track
        )
    };
    Ok(ok_json(&json!({
        "take": resp_take,
        "track": resp_track,
        "rate": rate,
        "from_frame": resp_from,
        "to_frame": resp_to,
        "from_secs": frames_to_secs(resp_from, rate),
        "to_secs": frames_to_secs(resp_to, rate),
        "points_capped": was_capped,
        "rebuilding": rebuilding,
        "growing": growing,
        "bin_count": bins.len(),
        "bins": bins.iter().map(waveform_bin_json).collect::<Vec<_>>(),
        "note": note,
    })))
}

/// `(rebuilding, growing)` for a waveform answer (F12). The service answers empty for a range
/// that has audio only while it builds a missing overview again, or while the take is recorded
/// and the overview lags behind. A take that is being recorded is never rebuilt, so "ask again
/// in a few seconds" is only said when a rebuild is really what is happening.
fn waveform_state(empty: bool, from: u64, to: u64, take_frames: u64, live: bool) -> (bool, bool) {
    if live {
        return (false, true);
    }
    (empty && from == to && from < take_frames, false)
}

fn edit_history(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let mut c = Conn::open(server)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;
    let (resp_take, version, cursor, steps, state) = match c.call(&Request::StudioEditHistory {
        take: take.to_owned(),
    })? {
        Response::StudioEditHistory {
            take,
            version,
            cursor,
            steps,
            state,
        } => (take, version, cursor, steps, state),
        other => return Err(unexpected(&other)),
    };

    let can_undo = cursor > 0;
    let can_redo = cursor < steps.len();
    let rendered_steps: Vec<J> = steps.iter().map(edit_step_json).collect();
    Ok(ok_json(&json!({
        "take": resp_take,
        "rate": rate,
        "version": version,
        "cursor": cursor,
        "can_undo": can_undo,
        "can_redo": can_redo,
        "steps": rendered_steps,
        "state": edit_state_json(&state, rate),
        "note": "Read non-destructive edit history and current edit state.",
    })))
}

// -------------------------------------------------------------------------------------------------
// Write tools
// -------------------------------------------------------------------------------------------------

fn remove_marker(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let id = str_arg(args, "id")?;

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    if !detail.markers.iter().any(|m| m.id == id) {
        let ids: Vec<&str> = detail.markers.iter().map(|m| m.id.as_str()).collect();
        return Err(if ids.is_empty() {
            format!("Take {take:?} has no markers to remove.")
        } else {
            format!(
                "Take {take:?} has no marker with id {id:?}. Available marker ids: {}.",
                ids.join(", ")
            )
        });
    }

    server.take_write()?;
    let detail = match c.call(&Request::StudioRemoveTakeMarker {
        take: take.to_owned(),
        id: id.to_owned(),
        by: StudioCaller::Agent,
    })? {
        Response::StudioTake { take } => take,
        other => return Err(unexpected(&other)),
    };
    let rate = detail.summary.rate;
    Ok(ok_json(&json!({
        "take": detail.summary.id,
        "removed_id": id,
        "marker_count": detail.markers.len(),
        "markers": detail
            .markers
            .iter()
            .map(|m| marker_json(m, rate))
            .collect::<Vec<_>>(),
        "note": format!("Removed marker {id:?} from take {:?}.", detail.summary.id),
    })))
}

fn cut(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let why = opt_str_arg(args, "why")?.unwrap_or("assistant").to_owned();
    let expect_version = opt_u64_arg(args, "expect_version")?;
    check_no_conflicting_pos(args, "from", "from_frame")?;
    check_no_conflicting_pos(args, "to", "to_frame")?;

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;

    let from_frame = resolve_pos(args, "from", "from_frame", rate)?;
    let to_frame = resolve_pos(args, "to", "to_frame", rate)?;
    if from_frame >= to_frame {
        return Err(
            "A cut must end after it starts (\"from\" must be earlier than \"to\").".into(),
        );
    }

    let label = format!(
        "Cut {}-{}",
        fmt_secs_label(frames_to_secs(from_frame, rate)),
        fmt_secs_label(frames_to_secs(to_frame, rate))
    );
    check_expected_version(expect_version, detail.edits.version)?;
    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![StudioEditOp::Cut {
            from: from_frame,
            to: to_frame,
            why,
        }],
        &label,
        expect_version,
        "Applied non-destructive cut as one undoable assistant step.",
    )
}

fn cut_edge_from_playhead(
    server: &NorseVoiceMcp,
    args: &Args,
    before: bool,
) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let default_why = if before { "trim-start" } else { "trim-end" };
    let why = opt_str_arg(args, "why")?.unwrap_or(default_why).to_owned();
    let expect_version = opt_u64_arg(args, "expect_version")?;
    check_no_conflicting_pos(args, "at", "at_frame")?;

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;
    let total = detail.summary.frames;

    let at_frame = resolve_pos(args, "at", "at_frame", rate)?;
    if total == 0 {
        return Err(format!("Take {take:?} has no recorded audio to cut."));
    }
    if at_frame > total {
        return Err(format!(
            "Position {at_frame} exceeds take length ({total} frames)."
        ));
    }
    let (from_frame, to_frame) = if before {
        if at_frame == 0 {
            return Err("Position must be after 0 to cut before the playhead.".into());
        }
        (0, at_frame)
    } else {
        if at_frame >= total {
            return Err(format!(
                "Position must be before the end of the take ({total} frames) to cut after the playhead."
            ));
        }
        (at_frame, total)
    };

    let label = format!(
        "Cut {}-{}",
        fmt_secs_label(frames_to_secs(from_frame, rate)),
        fmt_secs_label(frames_to_secs(to_frame, rate))
    );
    check_expected_version(expect_version, detail.edits.version)?;
    let note = if before {
        "Cut audio before the given position as one undoable assistant step."
    } else {
        "Cut audio after the given position as one undoable assistant step."
    };
    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![StudioEditOp::Cut {
            from: from_frame,
            to: to_frame,
            why,
        }],
        &label,
        expect_version,
        note,
    )
}

fn split_points(detail: &StudioTakeDetail) -> Vec<u64> {
    let mut v: Vec<u64> = detail
        .markers
        .iter()
        .filter(|m| m.kind == StudioMarkerKind::Split)
        .map(|m| m.frame)
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn split_at(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let expect_version = opt_u64_arg(args, "expect_version")?;
    check_no_conflicting_pos(args, "at", "at_frame")?;
    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;
    let total = detail.summary.frames;
    let at = resolve_pos(args, "at", "at_frame", rate)?;
    if at == 0 || at >= total {
        return Err(format!(
            "Position must be inside the take (after 0 and before {total} frames) to split it."
        ));
    }
    if split_points(&detail).contains(&at) {
        return Err("There is a split point there already.".into());
    }
    check_expected_version(expect_version, detail.edits.version)?;
    server.take_write()?;
    let label = format!("Split at {}", fmt_secs_label(frames_to_secs(at, rate)));
    match c.call(&Request::StudioAddTakeMarkers {
        take: take.to_owned(),
        markers: vec![StudioNewMarker {
            at_frame: at,
            label: "Split".into(),
            kind: StudioMarkerKind::Split,
        }],
        label: Some(label),
        by: StudioCaller::Agent,
    })? {
        Response::StudioEditApplied { take, applied } => Ok(ok_json(&edit_applied_json(
            &take,
            &applied,
            rate,
            "Set a split point on every track as one undoable assistant step. delete_piece \
             removes the piece between split points.",
        ))),
        other => Err(unexpected(&other)),
    }
}

fn delete_piece(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let expect_version = opt_u64_arg(args, "expect_version")?;
    check_no_conflicting_pos(args, "at", "at_frame")?;
    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;
    let total = detail.summary.frames;
    let at = resolve_pos(args, "at", "at_frame", rate)?;
    if at >= total {
        return Err(format!(
            "Position {at} is not inside the take ({total} frames)."
        ));
    }
    let points = split_points(&detail);
    if points.is_empty() {
        return Err(
            "This take has no split points. Set them with split_at first, or use cut for a range."
                .into(),
        );
    }
    let from = points
        .iter()
        .rev()
        .find(|&&p| p <= at)
        .copied()
        .unwrap_or(0);
    let to = points
        .iter()
        .find(|&&p| p > at)
        .copied()
        .unwrap_or(total)
        .min(total);
    check_expected_version(expect_version, detail.edits.version)?;
    let label = format!(
        "Delete piece {}-{}",
        fmt_secs_label(frames_to_secs(from, rate)),
        fmt_secs_label(frames_to_secs(to, rate))
    );
    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![StudioEditOp::Cut {
            from,
            to,
            why: "delete-piece".into(),
        }],
        &label,
        expect_version,
        "Deleted the piece between split points as one undoable assistant step; in Edited the \
         gap closes. Raw audio files are untouched.",
    )
}

fn clear_take(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let expect_version = opt_u64_arg(args, "expect_version")?;
    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;
    let total = detail.summary.frames;
    if total == 0 {
        return Err(format!("Take {take:?} has no recorded audio to clear."));
    }
    check_expected_version(expect_version, detail.edits.version)?;
    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![StudioEditOp::Cut {
            from: 0,
            to: total,
            why: "clear".into(),
        }],
        "Clear everything",
        expect_version,
        "Cleared the whole take in Edited as one undoable assistant step. Nothing was deleted \
         from disk; undo_assistant_edit brings it back.",
    )
}

fn restore_cut(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let cut_id = opt_str_arg(args, "id")?;
    let expect_version = opt_u64_arg(args, "expect_version")?;
    let has_range = has_arg(args, "from")
        || has_arg(args, "from_frame")
        || has_arg(args, "to")
        || has_arg(args, "to_frame");

    if cut_id.is_some() && has_range {
        return Err(
            "Pass either \"id\" or a \"from\"/\"to\" range to restore_cut, not both.".into(),
        );
    }

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;

    let (op, label) = if let Some(id) = cut_id {
        if !detail.edits.cuts.iter().any(|c| c.id == id) {
            let ids: Vec<&str> = detail.edits.cuts.iter().map(|c| c.id.as_str()).collect();
            return Err(if ids.is_empty() {
                format!("Take {take:?} has no active cuts to restore.")
            } else {
                format!(
                    "Take {take:?} has no active cut with id {id:?}. Active cut ids: {}.",
                    ids.join(", ")
                )
            });
        }
        (
            StudioEditOp::Restore { id: id.to_owned() },
            format!("Restore cut {id}"),
        )
    } else if has_range {
        check_no_conflicting_pos(args, "from", "from_frame")?;
        check_no_conflicting_pos(args, "to", "to_frame")?;
        let from_frame = resolve_pos(args, "from", "from_frame", rate)?;
        let to_frame = resolve_pos(args, "to", "to_frame", rate)?;
        if from_frame >= to_frame {
            return Err(
                "Restore range must end after it starts (\"from\" must be earlier than \"to\")."
                    .into(),
            );
        }
        let label = format!(
            "Restore {}-{}",
            fmt_secs_label(frames_to_secs(from_frame, rate)),
            fmt_secs_label(frames_to_secs(to_frame, rate))
        );
        (
            StudioEditOp::RestoreRange {
                from: from_frame,
                to: to_frame,
            },
            label,
        )
    } else {
        return Err(
            "Provide \"id\" (a cut id from get_take) or \"from\" and \"to\" to restore.".into(),
        );
    };

    check_expected_version(expect_version, detail.edits.version)?;
    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![op],
        &label,
        expect_version,
        "Restored cut audio as one undoable assistant step.",
    )
}

fn split_part(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let name = opt_str_arg(args, "name")?.unwrap_or("Part").to_owned();
    let expect_version = opt_u64_arg(args, "expect_version")?;
    check_no_conflicting_pos(args, "at", "at_frame")?;

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;
    let at_frame = resolve_pos(args, "at", "at_frame", rate)?;
    let label = format!("Split part \"{name}\"");
    check_expected_version(expect_version, detail.edits.version)?;

    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![StudioEditOp::Split { at: at_frame, name }],
        &label,
        expect_version,
        "Inserted part boundary as one undoable assistant step.",
    )
}

fn rename_take(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let name = str_arg(args, "name")?;
    if name.chars().count() > 120 {
        return Err("The name is too long: a take name can be at most 120 characters.".into());
    }
    server.take_write()?;
    let mut c = Conn::open(server)?;
    let detail = match c.call(&Request::StudioRenameTake {
        take: take.to_owned(),
        name: name.to_owned(),
    })? {
        Response::StudioTake { take } => take,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&json!({
        "take": take_summary_json(&detail.summary),
        "note": "Renamed the take. Only its display name changed; the take id, the files and \
                 the edits are the same.",
    })))
}

fn rename_part(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let new_name = str_arg(args, "name")?.to_owned();
    let expect_version = opt_u64_arg(args, "expect_version")?;
    check_no_conflicting_pos(args, "at", "at_frame")?;

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;

    let at_frame = resolve_part_target(args, &detail.edits.parts, rate)?;
    let label = format!("Rename part to \"{new_name}\"");
    check_expected_version(expect_version, detail.edits.version)?;

    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![StudioEditOp::RenamePart {
            at: at_frame,
            name: new_name,
        }],
        &label,
        expect_version,
        "Renamed part as one undoable assistant step.",
    )
}

fn list_chapters(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let mut c = Conn::open(server)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;
    let total = detail.summary.frames;
    let mut chapters = build_chapter_entries(&detail.edits, total, rate);
    // Chapters read again ("Retake chapter") and their readings, in play order.
    let play_order = crate::chapters::play_order(&mut c, take);
    if detail.edits.parts.iter().any(|p| p.plays_at.is_some())
        && let Some(list) = &play_order
    {
        chapters = play_order_entries(list, &detail.edits, rate);
    }
    let youtube_timestamps = format_youtube_timestamps_for_entries(&chapters);
    let rendered: Vec<J> = chapters
        .iter()
        .map(|ch| {
            json!({
                "index": ch.index,
                "name": ch.display_name,
                "raw_name": ch.raw_name,
                "at_frame": ch.raw_from,
                "at_secs": frames_to_secs(ch.raw_from, rate),
                "edited_from_frame": ch.edited_from,
                "edited_to_frame": ch.edited_to,
                "edited_from_secs": frames_to_secs(ch.edited_from, rate),
                "edited_to_secs": frames_to_secs(ch.edited_to, rate),
                "timestamp": ch.timestamp,
                "has_explicit_boundary": ch.has_explicit_boundary,
            })
        })
        .collect();
    let note = if rendered.is_empty() {
        "This take has no chapters yet. Call add_chapter to add one."
    } else {
        "Read chapters in raw and edited playback coordinates."
    };
    Ok(ok_json(&json!({
        "take": detail.summary.id,
        "rate": rate,
        "version": detail.edits.version,
        "raw_frames": total,
        "edited_frames": detail.edits.edited_frames,
        "chapters": rendered,
        "youtube_timestamps": youtube_timestamps,
        "readings": play_order.as_deref().unwrap_or_default().iter()
            .map(|ch| crate::chapters::chapter_json(ch, rate))
            .collect::<Vec<_>>(),
        "note": note,
    })))
}

/// [`ChapterEntry`]s from the service's chapter list, for a take where a chapter was read again
/// later and plays in its place.
fn play_order_entries(
    list: &[nv_ipc::StudioChapter],
    edits: &StudioEditState,
    rate: u32,
) -> Vec<ChapterEntry> {
    list.iter()
        .filter(|ch| ch.to_frame > ch.from_frame)
        .map(|ch| {
            let raw_from = ch
                .readings
                .iter()
                .find(|r| r.in_use)
                .or(ch.readings.first())
                .map_or(0, |r| r.from_frame);
            let secs = (ch.from_frame as f64 / f64::from(rate.max(1))).round() as u64;
            let timestamp = if secs >= 3600 {
                format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
            } else {
                format!("{:02}:{:02}", secs / 60, secs % 60)
            };
            let first = ch.readings.first().map_or(0, |r| r.from_frame);
            ChapterEntry {
                index: ch.number as usize,
                display_name: ch.name.clone(),
                raw_name: ch.name.clone(),
                raw_from,
                edited_from: ch.from_frame,
                edited_to: ch.to_frame,
                timestamp,
                has_explicit_boundary: edits.parts.iter().any(|p| p.at == first),
            }
        })
        .collect()
}

fn add_chapter(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let expect_version = opt_u64_arg(args, "expect_version")?;
    check_no_conflicting_pos(args, "at", "at_frame")?;

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;
    if args.get("from_script").and_then(J::as_bool) == Some(true) {
        if ["at", "at_frame", "name"]
            .iter()
            .any(|k| args.contains_key(*k))
        {
            return Err("from_script takes no position or name.".into());
        }
        if !detail.edits.parts.is_empty() {
            return Err("The take already has chapters. Change them instead.".into());
        }
        if detail.script_parts.is_empty() {
            return Err("The take was not recorded with a script that has headings.".into());
        }
        check_expected_version(expect_version, detail.edits.version)?;
        let split = |p: &nv_ipc::StudioPart| StudioEditOp::Split {
            at: p.at,
            name: p.name.clone(),
        };
        return apply_edit_request(
            server,
            &mut c,
            take,
            rate,
            detail.script_parts.iter().map(split).collect(),
            "Add chapters from the script",
            expect_version,
            "Added a chapter per script heading as one undoable assistant step.",
        );
    }
    let at_frame = resolve_pos(args, "at", "at_frame", rate)?;
    if at_frame > detail.summary.frames {
        return Err(format!(
            "Chapter position {at_frame} exceeds take length ({} frames).",
            detail.summary.frames
        ));
    }
    if detail.edits.parts.iter().any(|p| p.at == at_frame) {
        return Err(format!(
            "A chapter already starts at frame {at_frame}. Use rename_chapter or move_chapter instead."
        ));
    }
    let name = match opt_str_arg(args, "name")? {
        Some(raw) if !raw.trim().is_empty() => raw.trim().to_owned(),
        // What lies before the first boundary is a chapter too, the first, marked or not.
        _ if at_frame == 0 => "Chapter 1".to_owned(),
        _ => {
            let later = detail.edits.parts.iter().filter(|p| p.at > 0).count();
            format!("Chapter {}", later + 2)
        }
    };
    let label = format!("Add chapter \"{name}\"");
    check_expected_version(expect_version, detail.edits.version)?;

    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![StudioEditOp::Split { at: at_frame, name }],
        &label,
        expect_version,
        "Added chapter as one undoable assistant step.",
    )
}

fn rename_chapter(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let new_name = str_arg(args, "name")?.trim().to_owned();
    if new_name.is_empty() {
        return Err("Chapter \"name\" must not be empty.".into());
    }
    let expect_version = opt_u64_arg(args, "expect_version")?;
    check_no_conflicting_pos(args, "at", "at_frame")?;

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;

    let at_frame = resolve_part_target(args, &detail.edits.parts, rate)?;
    if at_frame != 0 && !detail.edits.parts.iter().any(|p| p.at == at_frame) {
        return Err(format!("No chapter boundary exists at frame {at_frame}."));
    }
    let label = format!("Rename chapter to \"{new_name}\"");
    check_expected_version(expect_version, detail.edits.version)?;

    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![StudioEditOp::RenamePart {
            at: at_frame,
            name: new_name,
        }],
        &label,
        expect_version,
        "Renamed chapter as one undoable assistant step.",
    )
}

fn move_chapter(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let expect_version = opt_u64_arg(args, "expect_version")?;
    check_no_conflicting_pos(args, "from", "from_frame")?;
    check_no_conflicting_pos(args, "to", "to_frame")?;

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;

    let from_frame = resolve_chapter_from_target(args, &detail.edits.parts, rate)?;
    if from_frame == 0 {
        return Err("Cannot move the initial chapter at frame 0.".into());
    }
    let existing = detail
        .edits
        .parts
        .iter()
        .find(|p| p.at == from_frame)
        .cloned()
        .ok_or_else(|| format!("No chapter boundary exists at frame {from_frame}."))?;
    let to_frame = resolve_pos(args, "to", "to_frame", rate)?;
    if to_frame == 0 {
        return Err("Cannot move a chapter boundary onto frame 0.".into());
    }
    if to_frame > detail.summary.frames {
        return Err(format!(
            "Target frame {to_frame} exceeds take length ({} frames).",
            detail.summary.frames
        ));
    }
    if to_frame == from_frame {
        return Err("Target position is identical to the chapter's current position.".into());
    }
    if detail.edits.parts.iter().any(|p| p.at == to_frame) {
        return Err(format!(
            "Another chapter already starts at frame {to_frame}."
        ));
    }

    let label = format!("Move chapter \"{}\"", existing.name);
    check_expected_version(expect_version, detail.edits.version)?;

    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![
            StudioEditOp::RemovePart { at: from_frame },
            StudioEditOp::Split {
                at: to_frame,
                name: existing.name,
            },
        ],
        &label,
        expect_version,
        "Moved chapter as one undoable assistant step.",
    )
}

fn remove_chapter(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let expect_version = opt_u64_arg(args, "expect_version")?;
    check_no_conflicting_pos(args, "at", "at_frame")?;

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;

    let at_frame = resolve_part_target(args, &detail.edits.parts, rate)?;
    let existing = detail
        .edits
        .parts
        .iter()
        .find(|p| p.at == at_frame)
        .cloned()
        .ok_or_else(|| format!("No chapter boundary exists at frame {at_frame}."))?;

    let label = format!("Remove chapter \"{}\"", existing.name);
    check_expected_version(expect_version, detail.edits.version)?;

    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![StudioEditOp::RemovePart { at: at_frame }],
        &label,
        expect_version,
        "Removed chapter as one undoable assistant step.",
    )
}

fn silence_range(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let track = str_arg(args, "track")?;
    let fill = match opt_str_arg(args, "fill")? {
        Some(raw) => parse_silence_fill(raw)?,
        None => StudioSilenceFill::Digital,
    };
    let expect_version = opt_u64_arg(args, "expect_version")?;
    check_no_conflicting_pos(args, "from", "from_frame")?;
    check_no_conflicting_pos(args, "to", "to_frame")?;

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    ensure_track_exists(&detail, track)?;
    let rate = detail.summary.rate;

    let from_frame = resolve_pos(args, "from", "from_frame", rate)?;
    let to_frame = resolve_pos(args, "to", "to_frame", rate)?;
    if from_frame >= to_frame {
        return Err(
            "Silence range must end after it starts (\"from\" must be earlier than \"to\").".into(),
        );
    }

    let label = format!(
        "Silence {track} {}-{}",
        fmt_secs_label(frames_to_secs(from_frame, rate)),
        fmt_secs_label(frames_to_secs(to_frame, rate))
    );
    check_expected_version(expect_version, detail.edits.version)?;
    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![StudioEditOp::Silence {
            track: track.to_owned(),
            from: from_frame,
            to: to_frame,
            fill,
        }],
        &label,
        expect_version,
        "Silenced track range as one undoable assistant step.",
    )
}

fn shift_track(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let track = str_arg(args, "track")?;
    let expect_version = opt_u64_arg(args, "expect_version")?;

    let raw_samples = opt_i64_arg(args, "samples")?;
    let raw_ms = opt_f64_arg(args, "ms")?;
    if raw_samples.is_some() && raw_ms.is_some() {
        return Err("Pass either \"samples\" or \"ms\" to shift_track, not both.".into());
    }
    if raw_samples.is_none() && raw_ms.is_none() {
        return Err(missing("samples"));
    }

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    ensure_track_exists(&detail, track)?;
    let rate = detail.summary.rate;

    let samples = match raw_samples {
        Some(s) => s,
        None => {
            let ms = raw_ms.expect("checked above");
            if rate == 0 {
                return Err(format!(
                    "Take {take:?} has no known sample rate, so \"ms\" cannot be converted; pass \"samples\" instead."
                ));
            }
            ((ms / 1000.0) * f64::from(rate)).round() as i64
        }
    };

    let label = format!("Shift {track} by {samples} samples");
    check_expected_version(expect_version, detail.edits.version)?;
    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        vec![StudioEditOp::Shift {
            track: track.to_owned(),
            samples,
        }],
        &label,
        expect_version,
        "Shifted track offset as one undoable assistant step.",
    )
}

fn edit_batch(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let label = str_arg(args, "label")?;
    let ops_raw = match args.get("ops") {
        Some(J::Array(arr)) => arr,
        Some(_) => {
            return Err("The argument \"ops\" must be a list of edit operation objects.".into());
        }
        None => return Err(missing("ops")),
    };
    // Enforce the 200-operation cap in limits.rs BEFORE taking a write rate-limit token or calling IPC.
    limits::check_edit_batch_len(ops_raw.len())?;

    let expect_version = opt_u64_arg(args, "expect_version")?;
    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;

    let mut ops = Vec::with_capacity(ops_raw.len());
    for (idx, item) in ops_raw.iter().enumerate() {
        let J::Object(obj) = item else {
            return Err(format!(
                "Operation #{} in \"ops\" must be a JSON object with an \"op\" field.",
                idx + 1
            ));
        };
        let parsed = parse_batch_op(obj, &detail, rate)
            .map_err(|e| format!("Operation #{} in \"ops\" is invalid: {e}", idx + 1))?;
        ops.push(parsed);
    }

    let op_count = ops.len();
    check_expected_version(expect_version, detail.edits.version)?;
    apply_edit_request(
        server,
        &mut c,
        take,
        rate,
        ops,
        label,
        expect_version,
        &format!("Applied batch of {op_count} edit operation(s) as one undoable assistant step."),
    )
}

fn undo_assistant_edit(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let expect_version = opt_u64_arg(args, "expect_version")?;

    let mut c = Conn::open(server)?;
    ensure_take_editable(&mut c, take)?;
    let detail = fetch_take_detail(&mut c, take)?;
    let rate = detail.summary.rate;
    check_expected_version(expect_version, detail.edits.version)?;

    let (cursor, steps) = match c.call(&Request::StudioEditHistory {
        take: take.to_owned(),
    })? {
        Response::StudioEditHistory { cursor, steps, .. } => (cursor, steps),
        other => return Err(unexpected(&other)),
    };
    if cursor == 0 {
        return Err(format!("There are no edits to undo on take {take:?}."));
    }
    if steps
        .get(cursor - 1)
        .is_some_and(|top| top.by != StudioCaller::Agent)
    {
        return Err(format!(
            "Cannot undo: the latest edit on take {take:?} was made by the person, not the \
             assistant."
        ));
    }

    server.take_write()?;
    let (resp_take, applied) = match c.call(&Request::StudioEditUndo {
        take: take.to_owned(),
        by: Some(StudioCaller::Agent),
        expect_version,
    })? {
        Response::StudioEditApplied { take, applied } => (take, applied),
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&edit_applied_json(
        &resp_take,
        &applied,
        rate,
        "Undid the assistant's latest edit step.",
    )))
}

#[allow(clippy::too_many_arguments)]
fn apply_edit_request(
    server: &NorseVoiceMcp,
    c: &mut Conn,
    take: &str,
    rate: u32,
    ops: Vec<StudioEditOp>,
    label: &str,
    expect_version: Option<u64>,
    note: &str,
) -> Result<CallToolResult, String> {
    server.take_write()?;
    let (resp_take, applied) = match c.call(&Request::StudioEditApply {
        take: take.to_owned(),
        ops,
        by: StudioCaller::Agent,
        label: label.to_owned(),
        expect_version,
    })? {
        Response::StudioEditApplied { take, applied } => (take, applied),
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&edit_applied_json(
        &resp_take, &applied, rate, note,
    )))
}

// -------------------------------------------------------------------------------------------------
// IPC & parsing helpers
// -------------------------------------------------------------------------------------------------

fn check_expected_version(expect_version: Option<u64>, actual: u64) -> Result<(), String> {
    if let Some(expected) = expect_version
        && expected != actual
    {
        return Err(format!(
            "The edits changed since you read them (expected version {expected}, current version is \
             {actual}). Read them again with get_take or edit_history."
        ));
    }
    Ok(())
}

fn fetch_take_detail(c: &mut Conn, take: &str) -> Result<StudioTakeDetail, String> {
    match c.call(&Request::StudioGetTake {
        take: take.to_owned(),
    })? {
        Response::StudioTake { take } => Ok(take),
        other => Err(unexpected(&other)),
    }
}

fn ensure_take_editable(c: &mut Conn, take: &str) -> Result<(), String> {
    let status = match c.call(&Request::StudioStatus)? {
        Response::StudioStatus { status } => status,
        other => return Err(unexpected(&other)),
    };
    if status.take_id.as_deref() == Some(take)
        && matches!(
            status.state,
            StudioTransportState::Recording | StudioTransportState::CountIn
        )
    {
        return Err("Stop the recording before editing this take.".into());
    }
    Ok(())
}

fn ensure_track_exists(detail: &StudioTakeDetail, track: &str) -> Result<(), String> {
    if detail.summary.tracks.iter().any(|t| t.name == track) {
        return Ok(());
    }
    let names: Vec<&str> = detail
        .summary
        .tracks
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    Err(format!(
        "Take {:?} has no track named {track:?}. Available tracks: {}.",
        detail.summary.id,
        names.join(", ")
    ))
}

fn parse_batch_op(
    obj: &Args,
    detail: &StudioTakeDetail,
    rate: u32,
) -> Result<StudioEditOp, String> {
    let op_name = str_arg(obj, "op")?;
    match op_name.to_ascii_lowercase().as_str() {
        "cut" => {
            check_no_conflicting_pos(obj, "from", "from_frame")?;
            check_no_conflicting_pos(obj, "to", "to_frame")?;
            let from = resolve_pos(obj, "from", "from_frame", rate)?;
            let to = resolve_pos(obj, "to", "to_frame", rate)?;
            if from >= to {
                return Err("a cut must end after it starts".into());
            }
            let why = opt_str_arg(obj, "why")?.unwrap_or("assistant").to_owned();
            Ok(StudioEditOp::Cut { from, to, why })
        }
        "restore" | "restore_cut" => {
            let id = str_arg(obj, "id")?.to_owned();
            Ok(StudioEditOp::Restore { id })
        }
        "restore-range" | "restore_range" => {
            check_no_conflicting_pos(obj, "from", "from_frame")?;
            check_no_conflicting_pos(obj, "to", "to_frame")?;
            let from = resolve_pos(obj, "from", "from_frame", rate)?;
            let to = resolve_pos(obj, "to", "to_frame", rate)?;
            if from >= to {
                return Err("restore-range must end after it starts".into());
            }
            Ok(StudioEditOp::RestoreRange { from, to })
        }
        "split" | "split_part" => {
            check_no_conflicting_pos(obj, "at", "at_frame")?;
            let at = resolve_pos(obj, "at", "at_frame", rate)?;
            let name = opt_str_arg(obj, "name")?.unwrap_or("Part").to_owned();
            Ok(StudioEditOp::Split { at, name })
        }
        "remove-part" | "remove_part" => {
            check_no_conflicting_pos(obj, "at", "at_frame")?;
            let at = resolve_pos(obj, "at", "at_frame", rate)?;
            Ok(StudioEditOp::RemovePart { at })
        }
        "rename-part" | "rename_part" => {
            check_no_conflicting_pos(obj, "at", "at_frame")?;
            let at = resolve_part_target(obj, &detail.edits.parts, rate)?;
            let name = str_arg(obj, "name")?.to_owned();
            Ok(StudioEditOp::RenamePart { at, name })
        }
        "silence" | "silence_range" => {
            let track = str_arg(obj, "track")?;
            ensure_track_exists(detail, track)?;
            check_no_conflicting_pos(obj, "from", "from_frame")?;
            check_no_conflicting_pos(obj, "to", "to_frame")?;
            let from = resolve_pos(obj, "from", "from_frame", rate)?;
            let to = resolve_pos(obj, "to", "to_frame", rate)?;
            if from >= to {
                return Err("silence must end after it starts".into());
            }
            let fill = match opt_str_arg(obj, "fill")? {
                Some(raw) => parse_silence_fill(raw)?,
                None => StudioSilenceFill::Digital,
            };
            Ok(StudioEditOp::Silence {
                track: track.to_owned(),
                from,
                to,
                fill,
            })
        }
        "remove-silence" | "remove_silence" => {
            let id = str_arg(obj, "id")?.to_owned();
            Ok(StudioEditOp::RemoveSilence { id })
        }
        "shift" | "shift_track" | "nudge" => {
            let track = str_arg(obj, "track")?;
            ensure_track_exists(detail, track)?;
            let raw_samples = opt_i64_arg(obj, "samples")?;
            let raw_ms = opt_f64_arg(obj, "ms")?;
            if raw_samples.is_some() && raw_ms.is_some() {
                return Err("pass either \"samples\" or \"ms\", not both".into());
            }
            let samples = match (raw_samples, raw_ms) {
                (Some(s), None) => s,
                (None, Some(ms)) => {
                    if rate == 0 {
                        return Err("cannot convert \"ms\" without a known sample rate".into());
                    }
                    ((ms / 1000.0) * f64::from(rate)).round() as i64
                }
                _ => return Err(missing("samples")),
            };
            Ok(StudioEditOp::Shift {
                track: track.to_owned(),
                samples,
            })
        }
        _ => Err(format!(
            "unknown op {op_name:?}. Valid ops: cut, restore, restore-range, split, remove-part, \
             rename-part, silence, remove-silence, shift."
        )),
    }
}

fn resolve_part_target(args: &Args, parts: &[StudioPart], rate: u32) -> Result<u64, String> {
    let has_pos = has_arg(args, "at") || has_arg(args, "at_frame");
    let raw_id = args.get("id").filter(|v| !v.is_null());

    if has_pos && raw_id.is_some() {
        return Err(
            "Pass either \"id\" or \"at\"/\"at_frame\" to identify the part, not both.".into(),
        );
    }
    if has_pos {
        return resolve_pos(args, "at", "at_frame", rate);
    }

    let Some(id_val) = raw_id else {
        return Err(
            "Provide \"id\" (part name, frame, or \"p1\") or \"at\" / \"at_frame\".".into(),
        );
    };

    if let Some(frame) = id_val.as_u64() {
        return Ok(frame);
    }
    let Some(raw_str) = id_val.as_str() else {
        return Err(
            "The argument \"id\" must be a part name, frame number, or \"p1\"..\"pN\".".into(),
        );
    };
    let s = raw_str.trim();
    if s.is_empty() {
        return Err("The argument \"id\" is empty; give a part name or frame.".into());
    }

    let exact: Vec<&StudioPart> = parts.iter().filter(|p| p.name == s).collect();
    if exact.len() == 1 {
        return Ok(exact[0].at);
    }
    if exact.len() > 1 {
        return Err(format!(
            "Multiple parts are named {s:?}; pass \"at\" or \"at_frame\" instead."
        ));
    }

    let ci: Vec<&StudioPart> = parts
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(s))
        .collect();
    if ci.len() == 1 {
        return Ok(ci[0].at);
    }
    if ci.len() > 1 {
        return Err(format!(
            "Multiple parts match {s:?}; pass \"at\" or \"at_frame\" instead."
        ));
    }

    if let Ok(frame) = s.parse::<u64>() {
        return Ok(frame);
    }

    if let Some(idx_str) = s
        .strip_prefix("chapter-")
        .or_else(|| s.strip_prefix("part-"))
        .or_else(|| s.strip_prefix("ch"))
        .or_else(|| s.strip_prefix("CH"))
        .or_else(|| s.strip_prefix('c'))
        .or_else(|| s.strip_prefix('C'))
        .or_else(|| s.strip_prefix('p'))
        .or_else(|| s.strip_prefix('P'))
        && let Ok(one_based) = idx_str.parse::<usize>()
        && one_based >= 1
    {
        if let Some(part) = parts.get(one_based - 1) {
            return Ok(part.at);
        }
        if one_based == 1 && !parts.iter().any(|p| p.at == 0) {
            return Ok(0);
        }
    }

    let available: Vec<String> = parts
        .iter()
        .map(|p| format!("{:?} (at frame {})", p.name, p.at))
        .collect();
    if available.is_empty() {
        Err(format!(
            "No part matching {s:?} was found (this take has no explicit split parts yet; use \
             at_frame: 0 to name the start, or split_part first)."
        ))
    } else {
        Err(format!(
            "No part matching {s:?} was found. Existing parts: {}.",
            available.join(", ")
        ))
    }
}

fn resolve_chapter_from_target(
    args: &Args,
    parts: &[StudioPart],
    rate: u32,
) -> Result<u64, String> {
    let has_from = has_arg(args, "from") || has_arg(args, "from_frame");
    let raw_id = args.get("id").filter(|v| !v.is_null());
    if has_from && raw_id.is_some() {
        return Err(
            "Pass either \"id\" or \"from\"/\"from_frame\" to identify the chapter, not both."
                .into(),
        );
    }
    if has_from {
        return resolve_pos(args, "from", "from_frame", rate);
    }
    resolve_part_target(args, parts, rate)
}

struct ChapterEntry {
    index: usize,
    display_name: String,
    raw_name: String,
    raw_from: u64,
    edited_from: u64,
    edited_to: u64,
    timestamp: String,
    has_explicit_boundary: bool,
}

fn build_chapter_entries(edits: &StudioEditState, total: u64, rate: u32) -> Vec<ChapterEntry> {
    if edits.parts.is_empty() || total == 0 || rate == 0 {
        return Vec::new();
    }
    let mut cuts: Vec<(u64, u64)> = edits
        .cuts
        .iter()
        .filter(|c| c.to > c.from)
        .map(|c| (c.from, c.to))
        .collect();
    cuts.sort_unstable();
    let mut union: Vec<(u64, u64)> = Vec::new();
    for (a, b) in cuts {
        match union.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => union.push((a, b)),
        }
    }
    let out_of = |t: u64| -> u64 {
        let mut cut = 0u64;
        for &(a, b) in &union {
            if b <= t {
                cut += b - a;
            } else if a < t {
                cut += t - a;
                break;
            } else {
                break;
            }
        }
        t - cut
    };
    let mut sorted_parts = edits.parts.clone();
    sorted_parts.sort_by_key(|p| p.at);
    let mut starts: Vec<(u64, String)> = vec![(0, String::new())];
    for p in &sorted_parts {
        let mut at = p.at;
        if let Some(&(_, b)) = union.iter().find(|&&(a, b)| a <= at && at < b) {
            at = b;
        }
        if at >= total {
            continue;
        }
        if at == 0 {
            starts[0].1.clone_from(&p.name);
        } else if !starts.last().is_some_and(|l| l.0 == at) {
            starts.push((at, p.name.clone()));
        }
    }
    let mut entries = Vec::new();
    for (i, (from_raw, raw_name)) in starts.iter().enumerate() {
        let to_raw = starts.get(i + 1).map_or(total, |s| s.0);
        let edited_from = out_of(*from_raw);
        let edited_to = out_of(to_raw);
        if edited_to <= edited_from {
            continue;
        }
        let idx = entries.len() + 1;
        let trimmed = raw_name.trim();
        let display_name = if trimmed.is_empty() {
            format!("Chapter {idx}")
        } else {
            trimmed.to_owned()
        };
        let secs = (edited_from as f64 / f64::from(rate)).round() as u64;
        let timestamp = if secs >= 3600 {
            format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
        } else {
            format!("{:02}:{:02}", secs / 60, secs % 60)
        };
        let has_explicit_boundary = sorted_parts.iter().any(|p| p.at == *from_raw);
        entries.push(ChapterEntry {
            index: idx,
            display_name,
            raw_name: raw_name.clone(),
            raw_from: *from_raw,
            edited_from,
            edited_to,
            timestamp,
            has_explicit_boundary,
        });
    }
    entries
}

fn format_youtube_timestamps_for_entries(entries: &[ChapterEntry]) -> String {
    let mut out = String::new();
    for e in entries {
        out.push_str(&format!("{} {}\n", e.timestamp, e.display_name));
    }
    out
}

fn has_arg(args: &Args, key: &str) -> bool {
    matches!(args.get(key), Some(v) if !v.is_null())
}

fn check_no_conflicting_pos(args: &Args, time_key: &str, frame_key: &str) -> Result<(), String> {
    if has_arg(args, time_key) && has_arg(args, frame_key) {
        return Err(format!(
            "Pass either {time_key:?} or {frame_key:?}, not both."
        ));
    }
    Ok(())
}

fn resolve_pos(args: &Args, time_key: &str, frame_key: &str, rate: u32) -> Result<u64, String> {
    if let Some(frame) = opt_u64_arg(args, frame_key)? {
        return Ok(frame);
    }
    let Some(raw) = args.get(time_key).filter(|v| !v.is_null()) else {
        return Err(missing(time_key));
    };
    let secs = parse_time_secs(raw, time_key)?;
    if rate == 0 {
        return Err(format!(
            "Take has no known sample rate, so {time_key:?} cannot be converted; pass \
             {frame_key:?} instead."
        ));
    }
    Ok(secs_to_frame(secs, rate))
}

fn opt_u64_arg(args: &Args, name: &str) -> Result<Option<u64>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("The argument {name:?} must be a whole number >= 0.")),
        Some(_) => Err(format!(
            "The argument {name:?} must be a whole number >= 0."
        )),
    }
}

fn opt_i64_arg(args: &Args, name: &str) -> Result<Option<i64>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("The argument {name:?} must be a whole integer.")),
        Some(_) => Err(format!("The argument {name:?} must be a whole integer.")),
    }
}

fn opt_f64_arg(args: &Args, name: &str) -> Result<Option<f64>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Number(n)) => n
            .as_f64()
            .filter(|v| v.is_finite())
            .map(Some)
            .ok_or_else(|| format!("The argument {name:?} must be a finite number.")),
        Some(_) => Err(format!("The argument {name:?} must be a finite number.")),
    }
}

fn parse_silence_fill(raw: &str) -> Result<StudioSilenceFill, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "digital" => Ok(StudioSilenceFill::Digital),
        "room-tone" | "room_tone" | "roomtone" => Ok(StudioSilenceFill::RoomTone),
        _ => Err(format!(
            "Invalid silence fill mode {raw:?}. Use \"digital\" or \"room-tone\"."
        )),
    }
}

fn secs_to_frame(secs: f64, rate: u32) -> u64 {
    let frames = (secs * f64::from(rate)).round();
    if !frames.is_finite() || frames <= 0.0 {
        0
    } else {
        frames as u64
    }
}

fn frames_to_secs(frames: u64, rate: u32) -> Option<f64> {
    if rate > 0 {
        Some(frames as f64 / f64::from(rate))
    } else {
        None
    }
}

fn fmt_secs_label(secs: Option<f64>) -> String {
    let s = secs.unwrap_or(0.0);
    format!("{s:.2}s")
}

// -------------------------------------------------------------------------------------------------
// JSON serialization helpers
// -------------------------------------------------------------------------------------------------

fn take_summary_json(s: &StudioTakeSummary) -> J {
    json!({
        "id": s.id,
        "name": s.name,
        "path": s.path,
        "started_iso": s.started_iso,
        "stopped_iso": s.stopped_iso,
        "rate": s.rate,
        "frames": s.frames,
        "duration_secs": s.duration_secs,
        "edited_frames": s.edited_frames,
        "edited_duration_secs": s.edited_duration_secs,
        "channels": s.channels,
        "tracks": s.tracks,
        "state": s.state,
        "size_bytes": s.size_bytes,
        "marker_count": s.marker_count,
        "pause_count": s.pause_count,
        "has_edits": s.has_edits,
        "edits_version": s.edits_version,
    })
}

fn marker_json(m: &nv_ipc::StudioMarker, rate: u32) -> J {
    json!({
        "id": m.id,
        "frame": m.frame,
        "at_secs": frames_to_secs(m.frame, rate),
        "kind": m.kind,
        "label": m.label,
        "by": m.by,
    })
}

fn edit_state_json(st: &StudioEditState, rate: u32) -> J {
    let cuts: Vec<J> = st
        .cuts
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "from": c.from,
                "to": c.to,
                "from_secs": frames_to_secs(c.from, rate),
                "to_secs": frames_to_secs(c.to, rate),
                "why": c.why,
                "by": c.by,
                "step": c.step,
            })
        })
        .collect();
    let silences: Vec<J> = st
        .silences
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "track": s.track,
                "from": s.from,
                "to": s.to,
                "from_secs": frames_to_secs(s.from, rate),
                "to_secs": frames_to_secs(s.to, rate),
                "fill": s.fill,
            })
        })
        .collect();
    let gains: Vec<J> = st
        .gains
        .iter()
        .map(|g| {
            json!({
                "id": g.id,
                "track": g.track,
                "from": g.from_frame,
                "to": g.to_frame,
                "from_secs": frames_to_secs(g.from_frame, rate),
                "to_secs": frames_to_secs(g.to_frame, rate),
                "gain_db": g.gain_db,
                "fade_ms": g.fade_ms,
                "why": g.why,
            })
        })
        .collect();
    let parts: Vec<J> = st
        .parts
        .iter()
        .map(|p| {
            json!({
                "at": p.at,
                "at_secs": frames_to_secs(p.at, rate),
                "name": p.name,
            })
        })
        .collect();
    json!({
        "version": st.version,
        "edited_frames": st.edited_frames,
        "edited_duration_secs": frames_to_secs(st.edited_frames, rate),
        "cuts": cuts,
        "silences": silences,
        "shifts": st.shifts,
        "parts": parts,
        "gains": gains,
    })
}

fn take_detail_json(detail: &StudioTakeDetail, note: &str) -> J {
    let rate = detail.summary.rate;
    let markers: Vec<J> = detail
        .markers
        .iter()
        .map(|m| marker_json(m, rate))
        .collect();
    let pauses: Vec<J> = detail
        .pauses
        .iter()
        .map(|p| {
            json!({
                "at_frame": p.at_frame,
                "at_secs": frames_to_secs(p.at_frame, rate),
                "wall_start": p.wall_start,
                "wall_end": p.wall_end,
                "seconds": p.seconds,
                "by": p.by,
                "reason": p.reason,
            })
        })
        .collect();
    let room_tone = detail.room_tone.as_ref().map(|rt| {
        json!({
            "captured": rt.captured,
            "from_frame": rt.from_frame,
            "from_secs": rt.from_frame.and_then(|f| frames_to_secs(f, rate)),
            "level_db": rt.level_db,
            "filled_spans": rt.filled_spans,
        })
    });
    let early_speech = detail.early_speech.as_ref().map(|e| {
        json!({
            "cut_id": e.cut_id,
            "from_frame": e.from,
            "from_secs": frames_to_secs(e.from, rate),
            "to_frame": e.to,
            "to_secs": frames_to_secs(e.to, rate),
            "speech_from_frame": e.speech_from,
            "speech_from_secs": frames_to_secs(e.speech_from, rate),
            "track": e.track,
            "note": "Someone spoke during the count-in, which is cut. Ask the person before \
                     keeping it; restore_cut with this cut_id brings it back.",
        })
    });
    json!({
        "summary": take_summary_json(&detail.summary),
        "markers": markers,
        "pauses": pauses,
        "edits": edit_state_json(&detail.edits, rate),
        "line_takes": detail.line_takes,
        "script_parts": detail.script_parts,
        "room_tone": room_tone,
        "early_speech": early_speech,
        "note": note,
    })
}

fn waveform_bin_json(b: &WaveformBin) -> J {
    json!({
        "min": clean_f32(b.min),
        "max": clean_f32(b.max),
        "rms": clean_f32(b.rms),
    })
}

fn clean_f32(v: f32) -> J {
    if v.is_finite() {
        json!((f64::from(v) * 100_000.0).round() / 100_000.0)
    } else {
        J::Null
    }
}

fn edit_step_json(step: &StudioEditStep) -> J {
    json!({
        "id": step.id,
        "by": step.by,
        "label": step.label,
        "tool": step.tool,
        "time": step.time,
        "change_count": step.change_count,
        "reverted": step.reverted,
    })
}

fn edit_applied_json(take: &str, applied: &StudioEditApplied, rate: u32, note: &str) -> J {
    let mut o = Map::new();
    o.insert("take".into(), json!(take));
    o.insert("version".into(), json!(applied.version));
    o.insert("step".into(), json!(applied.step));
    o.insert("by".into(), json!(applied.by));
    o.insert("label".into(), json!(applied.label));
    o.insert("edited_frames".into(), json!(applied.edited_frames));
    o.insert(
        "edited_duration_secs".into(),
        json!(frames_to_secs(applied.edited_frames, rate)),
    );
    o.insert("note".into(), json!(note));
    J::Object(o)
}

#[cfg(test)]
mod waveform_state_tests {
    use super::waveform_state;

    #[test]
    fn rebuilding_is_only_said_when_a_stopped_take_answers_empty() {
        // Stopped take, empty answer inside the audio: a rebuild is running.
        assert_eq!(waveform_state(true, 0, 0, 1_000, false), (true, false));
        // Stopped take with bins, or an empty range at the very end: not rebuilding.
        assert_eq!(waveform_state(false, 0, 500, 1_000, false), (false, false));
        assert_eq!(
            waveform_state(true, 1_000, 1_000, 1_000, false),
            (false, false)
        );
        // Recording: the take grows; never "rebuilding", even when the answer is empty.
        assert_eq!(waveform_state(true, 900, 900, 1_000, true), (false, true));
        assert_eq!(waveform_state(false, 0, 800, 1_000, true), (false, true));
    }
}
