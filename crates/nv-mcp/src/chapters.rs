//! "Retake chapter" MCP tools (D17.37, 18 Dec 2026): ask the person to read one chapter of
//! a stopped take again, and choose which reading of a chapter is heard.
//!
//! Safety (D17.10, D17.17, D17.29): the assistant never starts a recording. `request_retake_chapter`
//! only sends `StudioRequestRetakeChapter`, which the person confirms (or not) in Norse Voice.
//! Choosing a reading is an ordinary undoable edit step by the assistant.

use crate::NorseVoiceMcp;
use crate::script::{ensure_not_recording_or_paused, opt_u64_arg, req_u64_min};
use crate::studio::opt_f32_range;
use crate::tools::{Args, Conn, ok_json, str_arg, tool, unexpected, write};
use nv_ipc::{Request, Response, StudioCaller, StudioChapter};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Value as J, json};

/// The chapter tools.
pub(crate) fn tool_list() -> Vec<Tool> {
    vec![
        tool(
            "request_retake_chapter",
            "Ask the person to read one chapter of a stopped take again (\"Retake chapter\"). \
             Nothing is recorded until the person confirms in Norse Voice (D17.29). Then the take \
             is continued with the teleprompter on the chapter's first line, and the recording \
             stops by itself after its last line. The new reading plays in the chapter's place \
             (also in \"One file per chapter\") and the old one is cut, undoably; \
             choose_chapter_reading brings it back. Needs a take read from a script.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id from list_takes." },
                    "chapter": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based chapter number in play order (\"number\" in list_chapters' \"readings\")."
                    },
                    "count_in_secs": {
                        "type": "number",
                        "minimum": 0,
                        "maximum": 10,
                        "description": "Optional count-in before the first line (kept as a restorable cut)."
                    }
                },
                "required": ["take", "chapter"]
            }),
            write(),
        ),
        tool(
            "choose_chapter_reading",
            "Choose which reading of a chapter is heard, as one undoable assistant step: the other \
             readings are cut as \"chapter-retake\", and in the chosen one the latest take of each \
             line is used. Reading 1 is the first reading; later ones come from Retake chapter. \
             Blocked while recording.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id from list_takes." },
                    "chapter": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based chapter number in play order."
                    },
                    "reading": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based reading number (see list_chapters' \"readings\")."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version check."
                    }
                },
                "required": ["take", "chapter", "reading"]
            }),
            write(),
        ),
    ]
}

/// Dispatches a chapter tool call, returning `None` if `name` belongs elsewhere.
pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    args: &Args,
) -> Option<Result<CallToolResult, String>> {
    match name {
        "request_retake_chapter" => Some(request_retake_chapter(server, args)),
        "choose_chapter_reading" => Some(choose_chapter_reading(server, args)),
        _ => None,
    }
}

/// The chapters of `take` in play order with their readings, from the service.
pub(crate) fn play_order(c: &mut Conn, take: &str) -> Option<Vec<StudioChapter>> {
    match c.call(&Request::StudioListChapters {
        take: take.to_owned(),
    }) {
        Ok(Response::StudioChapters { chapters, .. }) => Some(chapters),
        _ => None,
    }
}

/// One chapter with its readings, for `list_chapters`.
pub(crate) fn chapter_json(ch: &StudioChapter, rate: u32) -> J {
    let secs = |f: u64| f as f64 / f64::from(rate.max(1));
    json!({
        "number": ch.number,
        "name": ch.name,
        "edited_from_secs": secs(ch.from_frame),
        "edited_to_secs": secs(ch.to_frame),
        "lines": ch.lines,
        "readings": ch.readings.iter().map(|r| json!({
            "reading": r.number,
            "raw_from_secs": secs(r.from_frame),
            "raw_to_secs": secs(r.to_frame),
            "duration_secs": r.duration_secs,
            "in_use": r.in_use,
        })).collect::<Vec<_>>(),
    })
}

fn chapter_arg(args: &Args, name: &str) -> Result<u32, String> {
    let v = req_u64_min(args, name, 1)?;
    u32::try_from(v).map_err(|_| format!("The argument {name:?} ({v}) is too large."))
}

fn request_retake_chapter(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let chapter = chapter_arg(args, "chapter")?;
    let count_in_secs = opt_f32_range(args, "count_in_secs", 0.0, 10.0)?;
    let mut c = Conn::open(server)?;
    server.take_write()?;
    // Safety (D17.10, D17.29): only ever the request-* variant, confirmed in the app.
    let pending = match c.call(&Request::StudioRequestRetakeChapter {
        take: take.to_owned(),
        chapter,
        count_in_secs,
    })? {
        Response::StudioPending { pending } => pending,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&json!({
        "pending_id": pending.id,
        "summary": pending.summary,
        "expires_in_secs": pending.expires_in_secs,
        "pending": pending,
        "note": "Recording has NOT started. Ask the person to confirm the request in Norse Voice \
                 before it expires; the chapter is then read with the teleprompter and the \
                 recording stops after its last line. Call studio_status to follow it.",
    })))
}

fn choose_chapter_reading(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let chapter = chapter_arg(args, "chapter")?;
    let reading = chapter_arg(args, "reading")?;
    let expect_version = opt_u64_arg(args, "expect_version")?;
    let mut c = Conn::open(server)?;
    ensure_not_recording_or_paused(&mut c, "choose a chapter reading")?;
    server.take_write()?;
    let (resp_take, applied) = match c.call(&Request::StudioChooseChapterReading {
        take: take.to_owned(),
        chapter,
        reading,
        by: StudioCaller::Agent,
        expect_version,
    })? {
        Response::StudioEditApplied { take, applied } => (take, applied),
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&json!({
        "take": resp_take,
        "chapter": chapter,
        "reading": reading,
        "version": applied.version,
        "step": applied.step,
        "by": applied.by,
        "label": applied.label,
        "edited_frames": applied.edited_frames,
        "undoable": true,
        "note": format!(
            "Reading {reading} of chapter {chapter} is now heard, as one undoable assistant step."
        ),
    })))
}
