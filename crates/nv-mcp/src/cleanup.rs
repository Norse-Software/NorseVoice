//! Recording Studio offline clean-up, loudness, and voice-matching MCP tools (Part 3, D17.17, D17.29).

use crate::NorseVoiceMcp;
use crate::script::{ensure_not_recording_or_paused, opt_bool_arg, opt_u64_arg};
use crate::studio::parse_time_secs;
use crate::tools::{Args, Conn, missing, ok_json, read_only, str_arg, tool, unexpected, write};
use nv_ipc::{
    DEFAULT_LINE_GAP_PAUSE_MS, LINE_GAP_PAUSE_MS, LINE_GAPS_SUMMARY_ID, Request, Response,
    StudioAnalysisJobState, StudioAnalysisKind, StudioAnalysisResult, StudioCaller, StudioFinding,
};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Map, Value as J, json};

const MIN_BREATH_DB: f32 = -20.0;
const MAX_BREATH_DB: f32 = -3.0;

const VALID_TARGETS: [&str; 5] = ["youtube-voice", "youtube", "podcast", "acx", "ebu-r128"];
const VALID_ANALYSIS_KINDS: [&str; 11] = [
    "silences",
    "tighten-pauses",
    "breaths",
    "reduce-breaths",
    "pops",
    "fix-pops",
    "clicks",
    "room-tone",
    "loudness",
    "check-target",
    "match-voice",
];

/// Offline clean-up, loudness, target-check, and voice-matching tools.
pub(crate) fn tool_list() -> Vec<Tool> {
    let take_prop = json!({
        "type": "string",
        "description": "Take id from list_takes."
    });
    let from_prop = json!({
        "type": ["number", "string"],
        "description": "Optional start position in seconds (for example 12.5) or \"hh:mm:ss.mmm\"."
    });
    let to_prop = json!({
        "type": ["number", "string"],
        "description": "Optional end position in seconds or \"hh:mm:ss.mmm\"."
    });
    let from_frame_prop = json!({
        "type": "integer",
        "minimum": 0,
        "description": "Optional exact start frame in raw time (alternative to \"from\")."
    });
    let to_frame_prop = json!({
        "type": "integer",
        "minimum": 0,
        "description": "Optional exact end frame in raw time (alternative to \"to\")."
    });

    vec![
        tool(
            "find_silences",
            "Find silent stretches in a take with timestamps, frame ranges, and levels. Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "min_s": {
                        "type": "number",
                        "minimum": 0.01,
                        "maximum": 3600.0,
                        "description": "Optional minimum silence duration in seconds (default 0.5)."
                    },
                    "threshold_db": {
                        "type": "number",
                        "minimum": -120.0,
                        "maximum": 0.0,
                        "description": "Optional silence threshold in dBFS (default: noise floor + 6 dB)."
                    }
                },
                "required": ["take"]
            }),
            read_only(),
        ),
        tool(
            "tighten_pauses",
            "Shorten pauses longer than longer_than_s down to to_s. With preview = true, only \
             returns the proposed pause cuts (read-only); otherwise applies them to the edit list \
             as one undoable assistant step.",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "longer_than_s": {
                        "type": "number",
                        "minimum": 0.05,
                        "maximum": 3600.0,
                        "description": "Pauses longer than this duration (seconds) will be shortened."
                    },
                    "to_s": {
                        "type": "number",
                        "minimum": 0.0,
                        "maximum": 3600.0,
                        "description": "Target pause duration in seconds (must be less than longer_than_s)."
                    },
                    "keep_breaths": {
                        "type": "boolean",
                        "description": "Optional: preserve breaths at pause edges (default true)."
                    },
                    "preview": {
                        "type": "boolean",
                        "description": "Optional: when true, only preview matches without editing (read-only; default false)."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version check when applying."
                    }
                },
                "required": ["take", "longer_than_s", "to_s"]
            }),
            write(),
        ),
        tool(
            "clean_line_gaps",
            "Clean gaps between lines (D17.47): on a take read with the teleprompter, the stretch \
             between two lines (a breath, the key or mouse click of Next line) becomes a natural \
             pause of room tone, also before the first line and after the last. Speech is never \
             cut; line changes where that is unsure are left and listed. With preview = true it \
             only returns the gaps (read-only); otherwise it applies them to the edit list as one \
             undoable assistant step. The recording files are never changed.",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "pause_ms": {
                        "type": "integer",
                        "minimum": 250,
                        "maximum": 1500,
                        "description": "Optional pause left from the last word of a line to the first of the next, in ms (default 500; half of it before the first line and after the last)."
                    },
                    "preview": {
                        "type": "boolean",
                        "description": "Optional: when true, only list the gaps without editing (read-only; default false)."
                    },
                    "skip_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional gap ids from a preview (\"g1\", \"g2\", ...) to leave as they are."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version check when applying."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "find_breaths",
            "Detect breath sounds in a take (or optional range) with frame ranges, strength, and \
             confidence. Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "from": from_prop,
                    "to": to_prop,
                    "from_frame": from_frame_prop,
                    "to_frame": to_frame_prop
                },
                "required": ["take"]
            }),
            read_only(),
        ),
        tool(
            "reduce_breaths",
            "Lower detected breath sounds by db (-20.0 to -3.0 dB): one non-destructive level \
             change per breath, with soft edges, in the edit list (the recording files are never \
             changed; playback and export both use it). With preview = true, only returns \
             candidates (read-only); otherwise applies as one undoable assistant step.",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "db": {
                        "type": "number",
                        "minimum": -20.0,
                        "maximum": -3.0,
                        "description": "Attenuation in dB, from -20.0 to -3.0 (for example -10.0)."
                    },
                    "skip_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional breath ids from find_breaths (for example [\"b2\"]) to leave untouched."
                    },
                    "preview": {
                        "type": "boolean",
                        "description": "Optional: when true, only preview detected breaths without editing (read-only; default false)."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version check when applying."
                    }
                },
                "required": ["take", "db"]
            }),
            write(),
        ),
        tool(
            "find_pops",
            "Detect plosive P-pops in a take (or optional range) with frame ranges and strength. \
             Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "from": from_prop,
                    "to": to_prop,
                    "from_frame": from_frame_prop,
                    "to_frame": to_frame_prop
                },
                "required": ["take"]
            }),
            read_only(),
        ),
        tool(
            "fix_pops",
            "Soften detected plosive pops (all or selected ids): one non-destructive -10 dB level \
             dip per pop, with soft edges, in the edit list (the recording files are never \
             changed; playback and export both use it). With preview = true, only lists \
             candidates (read-only); otherwise applies as one undoable assistant step.",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of pop ids from find_pops; omit to fix all detected pops."
                    },
                    "preview": {
                        "type": "boolean",
                        "description": "Optional: when true, only preview detected pops without editing (read-only; default false)."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version check when applying."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "find_clicks",
            "Detect mouth clicks in a take (or optional range) as marker/finding suggestions \
             only. ALWAYS read-only (D17.29: never auto-cuts audio).",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "from": from_prop,
                    "to": to_prop,
                    "from_frame": from_frame_prop,
                    "to_frame": to_frame_prop
                },
                "required": ["take"]
            }),
            read_only(),
        ),
        tool(
            "fill_room_tone",
            "Capture room tone and/or enable or disable filling cuts and silenced ranges in a take \
             with captured room tone as one undoable assistant step. Pass capture_only = true to \
             capture room tone without modifying the edit list.",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "on": {
                        "type": "boolean",
                        "description": "true to fill gaps with room tone, false to use digital silence (optional when capture_only = true)."
                    },
                    "capture_from": {
                        "type": ["number", "string"],
                        "description": "Optional start timestamp (seconds or \"hh:mm:ss.mmm\") to capture room tone from."
                    },
                    "capture_from_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional exact start frame to capture room tone from."
                    },
                    "capture_only": {
                        "type": "boolean",
                        "description": "Optional: when true, only capture room tone metadata/WAV without changing the edit list (default false)."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version check."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "measure_loudness",
            "Measure EBU R128 loudness (LUFS I/S/M, LRA), true peak (dBTP), RMS, and noise floor \
             for a take or range. Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "from": from_prop,
                    "to": to_prop,
                    "from_frame": from_frame_prop,
                    "to_frame": to_frame_prop,
                    "edited": {
                        "type": "boolean",
                        "description": "Optional: measure the edited timeline (default true) or raw recording (false)."
                    }
                },
                "required": ["take"]
            }),
            read_only(),
        ),
        tool(
            "check_target",
            "Check a take against platform loudness and peak standards (youtube-voice, youtube, \
             podcast, acx, or ebu-r128) with measured values and pass/fail per requirement. \
             Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "target": {
                        "type": "string",
                        "enum": ["youtube-voice", "youtube", "podcast", "acx", "ebu-r128"],
                        "description": "Platform target to check against."
                    },
                    "edited": {
                        "type": "boolean",
                        "description": "Optional: evaluate the edited timeline (default true) or raw recording (false)."
                    }
                },
                "required": ["take", "target"]
            }),
            read_only(),
        ),
        tool(
            "match_voice",
            "Analyse a take against a reference_take and suggest Voice EQ and level trim \
             adjustments. ALWAYS read-only (D17.29): apply any desired changes manually with \
             mixer_set.",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "reference_take": {
                        "type": "string",
                        "description": "Reference take id from list_takes whose vocal tone and level to match."
                    }
                },
                "required": ["take", "reference_take"]
            }),
            read_only(),
        ),
        tool(
            "analyse_start",
            "Start a background offline analysis or clean-up job on a take (silences, \
             tighten-pauses, breaths, reduce-breaths, pops, fix-pops, clicks, room-tone, \
             loudness, check-target, or match-voice) and return { job_id, fraction }. Read-only \
             detections and preview = true never mutate the edit list (clicks stays marker-only); \
             mutating jobs respect the recording lock and rate limit.",
            json!({
                "type": "object",
                "properties": {
                    "take": take_prop,
                    "kind": {
                        "type": "string",
                        "enum": VALID_ANALYSIS_KINDS,
                        "description": "Analysis or clean-up kind to run in the background."
                    },
                    "from": from_prop,
                    "to": to_prop,
                    "from_frame": from_frame_prop,
                    "to_frame": to_frame_prop,
                    "min_s": {
                        "type": "number",
                        "minimum": 0.01,
                        "maximum": 3600.0,
                        "description": "For \"silences\": optional minimum silence duration in seconds."
                    },
                    "threshold_db": {
                        "type": "number",
                        "minimum": -120.0,
                        "maximum": 0.0,
                        "description": "For \"silences\": optional silence threshold in dBFS."
                    },
                    "longer_than_s": {
                        "type": "number",
                        "minimum": 0.05,
                        "maximum": 3600.0,
                        "description": "For \"tighten-pauses\": pauses longer than this duration (seconds) will be shortened."
                    },
                    "to_s": {
                        "type": "number",
                        "minimum": 0.0,
                        "maximum": 3600.0,
                        "description": "For \"tighten-pauses\": target pause duration in seconds (must be < longer_than_s)."
                    },
                    "keep_breaths": {
                        "type": "boolean",
                        "description": "For \"tighten-pauses\": preserve breaths at pause edges (default true)."
                    },
                    "db": {
                        "type": "number",
                        "minimum": -20.0,
                        "maximum": -3.0,
                        "description": "For \"reduce-breaths\": attenuation in dB (-20.0 to -3.0)."
                    },
                    "skip_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "For \"reduce-breaths\": optional breath ids to leave untouched."
                    },
                    "ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "For \"fix-pops\": optional pop ids to repair; omit to fix all."
                    },
                    "preview": {
                        "type": "boolean",
                        "description": "For \"tighten-pauses\", \"reduce-breaths\", or \"fix-pops\": when true, preview candidates without editing (default false)."
                    },
                    "on": {
                        "type": "boolean",
                        "description": "For \"room-tone\": true to fill gaps with room tone, false for digital silence (optional when capture_only = true)."
                    },
                    "capture_from": {
                        "type": ["number", "string"],
                        "description": "For \"room-tone\": optional start timestamp (seconds or \"hh:mm:ss.mmm\") to capture room tone from."
                    },
                    "capture_from_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "For \"room-tone\": optional exact start frame to capture room tone from."
                    },
                    "capture_only": {
                        "type": "boolean",
                        "description": "For \"room-tone\": capture room tone without editing the edit list (default false)."
                    },
                    "edited": {
                        "type": "boolean",
                        "description": "For \"loudness\" or \"check-target\": evaluate edited timeline (default true) or raw (false)."
                    },
                    "target": {
                        "type": "string",
                        "enum": ["youtube-voice", "youtube", "podcast", "acx", "ebu-r128"],
                        "description": "For \"check-target\": platform loudness target to evaluate."
                    },
                    "reference_take": {
                        "type": "string",
                        "description": "For \"match-voice\": reference take id from list_takes."
                    }
                },
                "required": ["take", "kind"]
            }),
            write(),
        ),
        tool(
            "analyse_status",
            "Read where a background job started by analyse_start is: state (running, done, \
             failed or cancelled), progress, and once it has ended its findings (and the undo \
             step it applied, for a clean-up) or its error. Read-only. The service keeps the \
             last 16 finished jobs until it restarts.",
            json!({
                "type": "object",
                "properties": {
                    "job": {
                        "type": "string",
                        "description": "Analysis job id returned by analyse_start."
                    }
                },
                "required": ["job"]
            }),
            read_only(),
        ),
        tool(
            "analyse_cancel",
            "Cancel a running background analysis or clean-up job started by analyse_start and wait \
             for its worker thread to exit. Counts as one write toward the rate limit.",
            json!({
                "type": "object",
                "properties": {
                    "job": {
                        "type": "string",
                        "description": "Analysis job id returned by analyse_start."
                    }
                },
                "required": ["job"]
            }),
            write(),
        ),
    ]
}

/// Dispatches a clean-up or analysis tool call, returning `None` if `name` belongs elsewhere.
pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    args: &Args,
) -> Option<Result<CallToolResult, String>> {
    match name {
        "find_silences" => Some(find_silences(server, args)),
        "tighten_pauses" => Some(tighten_pauses(server, args)),
        "clean_line_gaps" => Some(clean_line_gaps(server, args)),
        "find_breaths" => Some(find_breaths(server, args)),
        "reduce_breaths" => Some(reduce_breaths(server, args)),
        "find_pops" => Some(find_pops(server, args)),
        "fix_pops" => Some(fix_pops(server, args)),
        "find_clicks" => Some(find_clicks(server, args)),
        "fill_room_tone" => Some(fill_room_tone(server, args)),
        "measure_loudness" => Some(measure_loudness(server, args)),
        "check_target" => Some(check_target(server, args)),
        "match_voice" => Some(match_voice(server, args)),
        "analyse_start" => Some(analyse_start(server, args)),
        "analyse_cancel" => Some(analyse_cancel(server, args)),
        "analyse_status" => Some(analyse_status(server, args)),
        _ => None,
    }
}

// -------------------------------------------------------------------------------------------------
// Clean-up & analysis tool handlers
// -------------------------------------------------------------------------------------------------

fn find_silences(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let min_s = opt_f32_range(args, "min_s", 0.01, 3600.0)?;
    let threshold_db = opt_f32_range(args, "threshold_db", -120.0, 0.0)?;

    let mut c = Conn::open(server)?;
    let result = run_analysis(
        &mut c,
        take,
        StudioAnalysisKind::Silences {
            min_s,
            threshold_db,
        },
        None,
    )?;
    let rate = fetch_take_rate(&mut c, &result.take);

    let note = format!(
        "Found {} silent stretch(es) in {:?}.",
        result.findings.len(),
        result.take
    );
    Ok(ok_json(&analysis_findings_json(&result, None, rate, &note)))
}

fn tighten_pauses(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let longer_than_s = req_f32_range(args, "longer_than_s", 0.05, 3600.0)?;
    let to_s = req_f32_range(args, "to_s", 0.0, 3600.0)?;
    if to_s >= longer_than_s {
        return Err(format!(
            "The argument \"to_s\" ({to_s}) must be strictly less than \"longer_than_s\" \
             ({longer_than_s})."
        ));
    }
    let keep_breaths = opt_bool_arg(args, "keep_breaths")?.unwrap_or(true);
    let preview = opt_bool_arg(args, "preview")?.unwrap_or(false);
    let parsed_version = opt_u64_arg(args, "expect_version")?;
    let expect_version = if preview { None } else { parsed_version };

    let mut c = Conn::open(server)?;
    if !preview {
        ensure_not_recording_or_paused(&mut c, "tighten pauses")?;
        server.take_write()?;
    }

    let result = run_analysis(
        &mut c,
        take,
        StudioAnalysisKind::TightenPauses {
            longer_than_s,
            to_s,
            keep_breaths,
            preview,
        },
        expect_version,
    )?;
    let rate = fetch_take_rate(&mut c, &result.take);

    let note = if preview {
        format!(
            "Preview only (no edits applied): {} pause(s) longer than {longer_than_s} s would be \
             shortened to {to_s} s.",
            result.findings.len()
        )
    } else {
        format!(
            "Tightened {} pause(s) longer than {longer_than_s} s to {to_s} s in {:?} as one \
             undoable assistant step.",
            result.findings.len(),
            result.take
        )
    };
    Ok(ok_json(&analysis_findings_json(
        &result,
        Some(preview),
        rate,
        &note,
    )))
}

fn clean_line_gaps(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let (lo, hi) = LINE_GAP_PAUSE_MS;
    let pause_ms = match opt_u64_arg(args, "pause_ms")? {
        None => DEFAULT_LINE_GAP_PAUSE_MS,
        Some(v) if (u64::from(lo)..=u64::from(hi)).contains(&v) => v as u32,
        Some(v) => {
            return Err(format!(
                "The argument \"pause_ms\" must be {lo} to {hi}, not {v}."
            ));
        }
    };
    let preview = opt_bool_arg(args, "preview")?.unwrap_or(false);
    let skip_ids = opt_string_array_allow_empty(args, "skip_ids")?;
    let parsed_version = opt_u64_arg(args, "expect_version")?;
    let expect_version = if preview { None } else { parsed_version };

    let mut c = Conn::open(server)?;
    if !preview {
        ensure_not_recording_or_paused(&mut c, "clean gaps between lines")?;
        server.take_write()?;
    }
    let result = run_analysis(
        &mut c,
        take,
        StudioAnalysisKind::CleanLineGaps {
            pause_ms,
            preview,
            skip_ids,
        },
        expect_version,
    )?;
    let rate = fetch_take_rate(&mut c, &result.take);
    let summary = result
        .findings
        .iter()
        .find(|f| f.id == LINE_GAPS_SUMMARY_ID)
        .map_or_else(String::new, |f| f.detail.clone());
    let note = if preview {
        format!(
            "Preview only (no edits applied): {summary}. Gaps are \"g\" findings; \"u\" \
             findings are line changes left as is."
        )
    } else if result.applied.is_some() {
        format!(
            "Cleaned {summary} in {:?} as one undoable assistant step.",
            result.take
        )
    } else {
        format!("Nothing needed changing in {:?} ({summary}).", result.take)
    };
    Ok(ok_json(&analysis_findings_json(
        &result,
        Some(preview),
        rate,
        &note,
    )))
}

fn find_breaths(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let mut c = Conn::open(server)?;
    let range = resolve_range(&mut c, take, args)?;
    let result = run_analysis(
        &mut c,
        take,
        StudioAnalysisKind::Breaths {
            from: range.from,
            to: range.to,
        },
        None,
    )?;

    let range_rate = range.rate.or_else(|| fetch_take_rate(&mut c, &result.take));
    let note = format!(
        "Detected {} breath(s) in {:?} (read-only).",
        result.findings.len(),
        result.take
    );
    Ok(ok_json(&analysis_findings_json(
        &result, None, range_rate, &note,
    )))
}

fn reduce_breaths(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let db = req_f32_range(args, "db", MIN_BREATH_DB, MAX_BREATH_DB)?;
    let skip_ids = opt_string_array_allow_empty(args, "skip_ids")?;
    let preview = opt_bool_arg(args, "preview")?.unwrap_or(false);
    let parsed_version = opt_u64_arg(args, "expect_version")?;
    let expect_version = if preview { None } else { parsed_version };

    let mut c = Conn::open(server)?;
    if !preview {
        ensure_not_recording_or_paused(&mut c, "reduce breaths")?;
        server.take_write()?;
    }

    let result = run_analysis(
        &mut c,
        take,
        StudioAnalysisKind::ReduceBreaths {
            db,
            preview,
            skip_ids: skip_ids.clone(),
        },
        expect_version,
    )?;
    let rate = fetch_take_rate(&mut c, &result.take);

    let note = if preview {
        format!(
            "Preview only (no edits applied): {} breath(s) would be lowered by {db} dB.",
            result.findings.len()
        )
    } else if result.applied.is_some() {
        format!(
            "Lowered {} breath(s) by {db} dB in {:?}: non-destructive level changes in the edit \
             list (playback and export both use them), as one undoable assistant step.",
            result.findings.len(),
            result.take
        )
    } else {
        format!(
            "No breaths to lower in {:?}; the edit list was not changed.",
            result.take
        )
    };
    let mut obj = match analysis_findings_json(&result, Some(preview), rate, &note) {
        J::Object(m) => m,
        _ => unreachable!(),
    };
    obj.insert("db".into(), json!(db));
    if !skip_ids.is_empty() {
        obj.insert("skip_ids".into(), json!(skip_ids));
    }
    Ok(ok_json(&J::Object(obj)))
}

fn find_pops(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let mut c = Conn::open(server)?;
    let range = resolve_range(&mut c, take, args)?;
    let result = run_analysis(
        &mut c,
        take,
        StudioAnalysisKind::Pops {
            from: range.from,
            to: range.to,
        },
        None,
    )?;
    let range_rate = range.rate.or_else(|| fetch_take_rate(&mut c, &result.take));

    let note = format!(
        "Detected {} plosive pop(s) in {:?} (read-only).",
        result.findings.len(),
        result.take
    );
    Ok(ok_json(&analysis_findings_json(
        &result, None, range_rate, &note,
    )))
}

fn fix_pops(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let ids = opt_nonempty_string_array(args, "ids")?;
    let preview = opt_bool_arg(args, "preview")?.unwrap_or(false);
    let parsed_version = opt_u64_arg(args, "expect_version")?;
    let expect_version = if preview { None } else { parsed_version };

    let mut c = Conn::open(server)?;
    if !preview {
        ensure_not_recording_or_paused(&mut c, "fix plosive pops")?;
        server.take_write()?;
    }

    let result = run_analysis(
        &mut c,
        take,
        StudioAnalysisKind::FixPops { ids, preview },
        expect_version,
    )?;
    let rate = fetch_take_rate(&mut c, &result.take);

    let note = if preview {
        format!(
            "Preview only (no edits applied): {} plosive pop(s) matched.",
            result.findings.len()
        )
    } else if result.applied.is_some() {
        format!(
            "Softened {} plosive pop(s) in {:?} with a -10 dB level dip each: non-destructive \
             level changes in the edit list (playback and export both use them), as one \
             undoable assistant step.",
            result.findings.len(),
            result.take
        )
    } else {
        format!(
            "No plosive pops to soften in {:?}; the edit list was not changed.",
            result.take
        )
    };
    Ok(ok_json(&analysis_findings_json(
        &result,
        Some(preview),
        rate,
        &note,
    )))
}

fn find_clicks(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let mut c = Conn::open(server)?;
    let range = resolve_range(&mut c, take, args)?;

    // Safety (D17.29): mouth clicks are ALWAYS read-only marker/finding suggestions; never auto-cut.
    let result = run_analysis(
        &mut c,
        take,
        StudioAnalysisKind::Clicks {
            from: range.from,
            to: range.to,
        },
        None,
    )?;
    let rate = range.rate.or_else(|| fetch_take_rate(&mut c, &result.take));
    let findings: Vec<J> = result
        .findings
        .iter()
        .map(|f| finding_json(f, rate))
        .collect();

    Ok(ok_json(&json!({
        "take": result.take,
        "markers_only": true,
        "finding_count": findings.len(),
        "findings": findings,
        "note": format!(
            "Detected {} mouth-click candidate(s) in {:?} as marker suggestions only (D17.29: \
             read-only, never auto-cut). Use add_marker to place timeline markers.",
            result.findings.len(),
            result.take
        ),
    })))
}

fn fill_room_tone(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let capture_only = opt_bool_arg(args, "capture_only")?.unwrap_or(false);
    let on = match opt_bool_arg(args, "on")? {
        Some(b) => b,
        None if capture_only => false,
        None => return Err(missing("on")),
    };
    let expect_version = if capture_only {
        None
    } else {
        opt_u64_arg(args, "expect_version")?
    };

    let mut c = Conn::open(server)?;
    let mut cached_rate = None;
    let capture_from = resolve_optional_frame(
        &mut c,
        take,
        args,
        "capture_from",
        "capture_from_frame",
        &mut cached_rate,
    )?;

    ensure_not_recording_or_paused(&mut c, "change room-tone fill")?;
    server.take_write()?;

    let result = run_analysis(
        &mut c,
        take,
        StudioAnalysisKind::RoomTone {
            capture_from,
            on,
            capture_only,
        },
        expect_version,
    )?;
    let rate = cached_rate.or_else(|| fetch_take_rate(&mut c, &result.take));
    let findings: Vec<J> = result
        .findings
        .iter()
        .map(|f| finding_json(f, rate))
        .collect();

    let note = if capture_only {
        format!(
            "Captured room tone for {:?} without modifying the edit list.",
            result.take
        )
    } else if on {
        format!(
            "Enabled room-tone gap fill on {:?} as one undoable assistant step.",
            result.take
        )
    } else {
        format!(
            "Disabled room-tone gap fill on {:?} as one undoable assistant step.",
            result.take
        )
    };

    Ok(ok_json(&json!({
        "take": result.take,
        "on": on,
        "capture_only": capture_only,
        "findings": findings,
        "applied": result.applied,
        "undoable": result.applied.is_some(),
        "note": note,
    })))
}

fn measure_loudness(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let edited = opt_bool_arg(args, "edited")?.unwrap_or(true);
    let mut c = Conn::open(server)?;
    let range = resolve_range(&mut c, take, args)?;

    let result = run_analysis(
        &mut c,
        take,
        StudioAnalysisKind::Loudness {
            from: range.from,
            to: range.to,
            edited,
        },
        None,
    )?;

    Ok(ok_json(&json!({
        "take": result.take,
        "edited": edited,
        "loudness": result.loudness,
        "note": format!("Measured loudness for {:?}.", result.take),
    })))
}

fn check_target(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let target = parse_target_id(str_arg(args, "target")?)?;
    let edited = opt_bool_arg(args, "edited")?.unwrap_or(true);

    let mut c = Conn::open(server)?;
    let result = run_analysis(
        &mut c,
        take,
        StudioAnalysisKind::CheckTarget {
            target: target.to_owned(),
            edited,
        },
        None,
    )?;

    let passed = result.target_check.as_ref().map(|t| t.passed);
    let note = match passed {
        Some(true) => format!("{:?} meets the {target} target.", result.take),
        Some(false) => format!(
            "{:?} does not meet every {target} requirement.",
            result.take
        ),
        None => format!("Checked {:?} against target {target}.", result.take),
    };
    Ok(ok_json(&json!({
        "take": result.take,
        "target": target,
        "edited": edited,
        "target_check": result.target_check,
        "loudness": result.loudness,
        "note": note,
    })))
}

fn match_voice(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let reference_take = str_arg(args, "reference_take")?;

    let mut c = Conn::open(server)?;
    let result = run_analysis(
        &mut c,
        take,
        StudioAnalysisKind::MatchVoice {
            reference_take: reference_take.to_owned(),
        },
        None,
    )?;

    Ok(ok_json(&json!({
        "take": result.take,
        "reference_take": reference_take,
        "suggested_params": result.suggested_params,
        "loudness": result.loudness,
        "note": format!(
            "Suggested {} Voice EQ/level adjustment(s) to match {:?} (read-only per D17.29; \
             apply desired settings manually with mixer_set).",
            result.suggested_params.len(),
            reference_take
        ),
    })))
}

fn analyse_start(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let kind_name = parse_analysis_kind_name(str_arg(args, "kind")?)?;

    let mut c = Conn::open(server)?;
    let kind = build_analysis_kind(&mut c, take, kind_name, args)?;
    let is_mutating = matches!(
        kind,
        StudioAnalysisKind::TightenPauses { preview: false, .. }
            | StudioAnalysisKind::ReduceBreaths { preview: false, .. }
            | StudioAnalysisKind::FixPops { preview: false, .. }
            | StudioAnalysisKind::RoomTone { .. }
            | StudioAnalysisKind::CleanLineGaps { preview: false, .. }
    );
    if is_mutating {
        ensure_not_recording_or_paused(&mut c, "start mutating clean-up")?;
    }
    server.take_write()?;

    let (job_id, fraction) = match c.call(&Request::StudioAnalyseStart {
        take: take.to_owned(),
        kind,
        by: StudioCaller::Agent,
    })? {
        Response::StudioAnalysisJob { job_id, fraction } => (job_id, fraction),
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&json!({
        "job_id": job_id,
        "fraction": fraction,
        "take": take,
        "kind": kind_name,
        "mutating": is_mutating,
        "note": format!(
            "Started background analysis job {job_id:?} ({kind_name}) on {take:?}. Use \
             analyse_status with \"job\" to read its progress and result, and analyse_cancel \
             to stop it."
        ),
    })))
}

fn analyse_status(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let job_id = if args.get("job").is_some_and(|v| !v.is_null()) {
        str_arg(args, "job")?
    } else if args.get("job_id").is_some_and(|v| !v.is_null()) {
        str_arg(args, "job_id")?
    } else {
        str_arg(args, "job")?
    };
    let mut c = Conn::open(server)?;
    let status = match c.call(&Request::StudioAnalyseStatus {
        job_id: job_id.to_owned(),
    })? {
        Response::StudioAnalysisStatus { status } => status,
        other => return Err(unexpected(&other)),
    };
    let findings = status.result.as_ref().map_or(0, |r| r.findings.len());
    let (state, note) = match status.state {
        StudioAnalysisJobState::Running => (
            "running",
            format!(
                "Job {:?} is running ({:.0}%). Ask again later.",
                status.job_id,
                status.fraction * 100.0
            ),
        ),
        StudioAnalysisJobState::Done => (
            "done",
            match status.result.as_ref().and_then(|r| r.applied.as_ref()) {
                Some(a) => format!(
                    "Job {:?} is done: {findings} finding(s), applied as undo step {} ({:?}).",
                    status.job_id, a.step, a.label
                ),
                None => format!(
                    "Job {:?} is done: {findings} finding(s); the edit list was not changed.",
                    status.job_id
                ),
            },
        ),
        StudioAnalysisJobState::Failed => (
            "failed",
            format!(
                "Job {:?} failed: {}",
                status.job_id,
                status.error.as_deref().unwrap_or("no reason given")
            ),
        ),
        StudioAnalysisJobState::Cancelled => (
            "cancelled",
            format!("Job {:?} was cancelled before it finished.", status.job_id),
        ),
    };
    let mut obj = Map::new();
    if let Some(result) = &status.result {
        let rate = fetch_take_rate(&mut c, &result.take);
        if let J::Object(m) = analysis_findings_json(result, None, rate, &note) {
            obj = m;
        }
        obj.insert("applied".into(), json!(result.applied));
        obj.insert("loudness".into(), json!(result.loudness));
        obj.insert("target_check".into(), json!(result.target_check));
        obj.insert("suggested_params".into(), json!(result.suggested_params));
    }
    obj.insert("job_id".into(), json!(status.job_id));
    obj.insert("take".into(), json!(status.take));
    obj.insert("state".into(), json!(state));
    obj.insert("fraction".into(), json!(status.fraction));
    if let Some(e) = &status.error {
        obj.insert("error".into(), json!(e));
    }
    obj.insert("note".into(), json!(note));
    Ok(ok_json(&J::Object(obj)))
}

fn analyse_cancel(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let job_id = if args.get("job").is_some_and(|v| !v.is_null()) {
        str_arg(args, "job")?
    } else if args.get("job_id").is_some_and(|v| !v.is_null()) {
        str_arg(args, "job_id")?
    } else {
        str_arg(args, "job")?
    };

    let mut c = Conn::open(server)?;
    server.take_write()?;
    let (resp_job_id, fraction) = match c.call(&Request::StudioAnalyseCancel {
        job_id: job_id.to_owned(),
    })? {
        Response::StudioAnalysisJob { job_id, fraction } => (job_id, fraction),
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&json!({
        "job_id": resp_job_id,
        "fraction": fraction,
        "note": format!("Requested cancellation of analysis job {resp_job_id:?}."),
    })))
}

// -------------------------------------------------------------------------------------------------
// IPC & parsing helpers
// -------------------------------------------------------------------------------------------------

fn fetch_take_rate(c: &mut Conn, take: &str) -> Option<u32> {
    match c.call(&Request::StudioGetTake {
        take: take.to_owned(),
    }) {
        Ok(Response::StudioTake { take }) => Some(take.summary.rate),
        _ => None,
    }
}

fn run_analysis(
    c: &mut Conn,
    take: &str,
    kind: StudioAnalysisKind,
    expect_version: Option<u64>,
) -> Result<StudioAnalysisResult, String> {
    match c.call(&Request::StudioAnalyse {
        take: take.to_owned(),
        kind,
        by: StudioCaller::Agent,
        expect_version,
    })? {
        Response::StudioAnalysis { result } => Ok(result),
        other => Err(unexpected(&other)),
    }
}

struct FrameRange {
    from: Option<u64>,
    to: Option<u64>,
    rate: Option<u32>,
}

fn resolve_range(c: &mut Conn, take: &str, args: &Args) -> Result<FrameRange, String> {
    let mut cached_rate = None;
    let from = resolve_optional_frame(c, take, args, "from", "from_frame", &mut cached_rate)?;
    let to = resolve_optional_frame(c, take, args, "to", "to_frame", &mut cached_rate)?;
    if let (Some(f), Some(t)) = (from, to)
        && f >= t
    {
        return Err(format!(
            "Invalid range: start ({f} frames) must be before end ({t} frames)."
        ));
    }
    Ok(FrameRange {
        from,
        to,
        rate: cached_rate,
    })
}

fn resolve_optional_frame(
    c: &mut Conn,
    take: &str,
    args: &Args,
    secs_key: &str,
    frame_key: &str,
    cached_rate: &mut Option<u32>,
) -> Result<Option<u64>, String> {
    let explicit_frame = opt_u64_arg(args, frame_key)?;
    let secs_val = args.get(secs_key).filter(|v| !v.is_null());
    match (explicit_frame, secs_val) {
        (Some(_), Some(_)) => Err(format!(
            "Pass either {secs_key:?} or {frame_key:?}, not both."
        )),
        (Some(frame), None) => Ok(Some(frame)),
        (None, None) => Ok(None),
        (None, Some(raw)) => {
            let secs = parse_time_secs(raw, secs_key)?;
            let rate = match *cached_rate {
                Some(r) => r,
                None => {
                    let detail = match c.call(&Request::StudioGetTake {
                        take: take.to_owned(),
                    })? {
                        Response::StudioTake { take } => take,
                        other => return Err(unexpected(&other)),
                    };
                    let r = detail.summary.rate;
                    *cached_rate = Some(r);
                    r
                }
            };
            if rate == 0 {
                return Err(format!(
                    "Take {take:?} has no known sample rate, so {secs_key:?} cannot be \
                     converted; pass {frame_key:?} instead."
                ));
            }
            let frames = (secs * f64::from(rate)).round();
            Ok(Some(if !frames.is_finite() || frames <= 0.0 {
                0
            } else {
                frames as u64
            }))
        }
    }
}

fn opt_f32_range(args: &Args, name: &str, min: f32, max: f32) -> Result<Option<f32>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Number(n)) => {
            let Some(f) = n.as_f64().filter(|x| x.is_finite()) else {
                return Err(format!("The argument {name:?} must be a finite number."));
            };
            let v = f as f32;
            if !(min..=max).contains(&v) {
                return Err(format!(
                    "The argument {name:?} must be between {min} and {max} (got {f})."
                ));
            }
            Ok(Some(v))
        }
        Some(_) => Err(format!("The argument {name:?} must be a number.")),
    }
}

fn req_f32_range(args: &Args, name: &str, min: f32, max: f32) -> Result<f32, String> {
    if !args.contains_key(name) || args.get(name) == Some(&J::Null) {
        return Err(missing(name));
    }
    opt_f32_range(args, name, min, max)?.ok_or_else(|| missing(name))
}

fn opt_nonempty_string_array(args: &Args, name: &str) -> Result<Option<Vec<String>>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Array(items)) => {
            if items.is_empty() {
                return Err(format!(
                    "The argument {name:?} is empty; omit it to apply to all items, or pass id(s)."
                ));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(format!(
                        "Every item in {name:?} must be a non-empty string."
                    ));
                };
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(format!(
                        "Every item in {name:?} must be a non-empty string."
                    ));
                }
                out.push(trimmed.to_owned());
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!("The argument {name:?} must be a list of strings.")),
    }
}

fn opt_string_array_allow_empty(args: &Args, name: &str) -> Result<Vec<String>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(Vec::new()),
        Some(J::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(format!(
                        "Every item in {name:?} must be a non-empty string."
                    ));
                };
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(format!(
                        "Every item in {name:?} must be a non-empty string."
                    ));
                }
                out.push(trimmed.to_owned());
            }
            Ok(out)
        }
        Some(_) => Err(format!("The argument {name:?} must be a list of strings.")),
    }
}

fn parse_analysis_kind_name(raw: &str) -> Result<&'static str, String> {
    let norm = raw.trim().to_ascii_lowercase().replace('_', "-");
    match norm.as_str() {
        "silences" | "find-silences" => Ok("silences"),
        "tighten-pauses" => Ok("tighten-pauses"),
        "breaths" | "find-breaths" => Ok("breaths"),
        "reduce-breaths" => Ok("reduce-breaths"),
        "pops" | "find-pops" => Ok("pops"),
        "fix-pops" => Ok("fix-pops"),
        "clicks" | "find-clicks" => Ok("clicks"),
        "room-tone" | "fill-room-tone" => Ok("room-tone"),
        "loudness" | "measure-loudness" => Ok("loudness"),
        "check-target" => Ok("check-target"),
        "match-voice" => Ok("match-voice"),
        _ => Err(format!(
            "Unknown analysis kind {raw:?}. Valid kinds are: {}.",
            VALID_ANALYSIS_KINDS.join(", ")
        )),
    }
}

fn build_analysis_kind(
    c: &mut Conn,
    take: &str,
    kind_name: &str,
    args: &Args,
) -> Result<StudioAnalysisKind, String> {
    match kind_name {
        "silences" => {
            let min_s = opt_f32_range(args, "min_s", 0.01, 3600.0)?;
            let threshold_db = opt_f32_range(args, "threshold_db", -120.0, 0.0)?;
            Ok(StudioAnalysisKind::Silences {
                min_s,
                threshold_db,
            })
        }
        "tighten-pauses" => {
            let longer_than_s = req_f32_range(args, "longer_than_s", 0.05, 3600.0)?;
            let to_s = req_f32_range(args, "to_s", 0.0, 3600.0)?;
            if to_s >= longer_than_s {
                return Err(format!(
                    "The argument \"to_s\" ({to_s}) must be strictly less than \"longer_than_s\" \
                     ({longer_than_s})."
                ));
            }
            let keep_breaths = opt_bool_arg(args, "keep_breaths")?.unwrap_or(true);
            let preview = opt_bool_arg(args, "preview")?.unwrap_or(false);
            Ok(StudioAnalysisKind::TightenPauses {
                longer_than_s,
                to_s,
                keep_breaths,
                preview,
            })
        }
        "breaths" => {
            let range = resolve_range(c, take, args)?;
            Ok(StudioAnalysisKind::Breaths {
                from: range.from,
                to: range.to,
            })
        }
        "reduce-breaths" => {
            let db = req_f32_range(args, "db", MIN_BREATH_DB, MAX_BREATH_DB)?;
            let preview = opt_bool_arg(args, "preview")?.unwrap_or(false);
            let skip_ids = opt_string_array_allow_empty(args, "skip_ids")?;
            Ok(StudioAnalysisKind::ReduceBreaths {
                db,
                preview,
                skip_ids,
            })
        }
        "pops" => {
            let range = resolve_range(c, take, args)?;
            Ok(StudioAnalysisKind::Pops {
                from: range.from,
                to: range.to,
            })
        }
        "fix-pops" => {
            let ids = opt_nonempty_string_array(args, "ids")?;
            let preview = opt_bool_arg(args, "preview")?.unwrap_or(false);
            Ok(StudioAnalysisKind::FixPops { ids, preview })
        }
        "clicks" => {
            // Safety (D17.29): mouth clicks are ALWAYS read-only marker/finding suggestions.
            let range = resolve_range(c, take, args)?;
            Ok(StudioAnalysisKind::Clicks {
                from: range.from,
                to: range.to,
            })
        }
        "room-tone" => {
            let capture_only = opt_bool_arg(args, "capture_only")?.unwrap_or(false);
            let on = match opt_bool_arg(args, "on")? {
                Some(b) => b,
                None if capture_only => false,
                None => return Err(missing("on")),
            };
            let mut cached_rate = None;
            let capture_from = resolve_optional_frame(
                c,
                take,
                args,
                "capture_from",
                "capture_from_frame",
                &mut cached_rate,
            )?;
            Ok(StudioAnalysisKind::RoomTone {
                capture_from,
                on,
                capture_only,
            })
        }
        "loudness" => {
            let edited = opt_bool_arg(args, "edited")?.unwrap_or(true);
            let range = resolve_range(c, take, args)?;
            Ok(StudioAnalysisKind::Loudness {
                from: range.from,
                to: range.to,
                edited,
            })
        }
        "check-target" => {
            let target = parse_target_id(str_arg(args, "target")?)?.to_owned();
            let edited = opt_bool_arg(args, "edited")?.unwrap_or(true);
            Ok(StudioAnalysisKind::CheckTarget { target, edited })
        }
        "match-voice" => {
            let reference_take = str_arg(args, "reference_take")?.to_owned();
            Ok(StudioAnalysisKind::MatchVoice { reference_take })
        }
        _ => unreachable!("validated by parse_analysis_kind_name"),
    }
}

pub(crate) fn parse_target_id(raw: &str) -> Result<&'static str, String> {
    let norm = raw.trim().to_ascii_lowercase();
    VALID_TARGETS
        .into_iter()
        .find(|&t| t == norm)
        .ok_or_else(|| {
            format!(
                "Unknown target {raw:?}. Valid targets are: {}.",
                VALID_TARGETS.join(", ")
            )
        })
}

fn finding_json(f: &StudioFinding, rate: Option<u32>) -> J {
    let mut o = Map::new();
    o.insert("id".into(), json!(f.id));
    o.insert("from_frame".into(), json!(f.from_frame));
    o.insert("to_frame".into(), json!(f.to_frame));
    if let Some(r) = rate.filter(|&r| r > 0) {
        o.insert(
            "from_secs".into(),
            json!(f.from_frame as f64 / f64::from(r)),
        );
        o.insert("to_secs".into(), json!(f.to_frame as f64 / f64::from(r)));
    }
    o.insert("strength_db".into(), json!(f.strength_db));
    o.insert("detail".into(), json!(f.detail));
    J::Object(o)
}

fn analysis_findings_json(
    result: &StudioAnalysisResult,
    preview: Option<bool>,
    rate: Option<u32>,
    note: &str,
) -> J {
    let findings: Vec<J> = result
        .findings
        .iter()
        .map(|f| finding_json(f, rate))
        .collect();
    let mut o = Map::new();
    o.insert("take".into(), json!(result.take));
    if let Some(p) = preview {
        o.insert("preview".into(), json!(p));
    }
    o.insert("finding_count".into(), json!(findings.len()));
    o.insert("findings".into(), json!(findings));
    if preview.is_some() {
        o.insert("applied".into(), json!(result.applied));
        o.insert("undoable".into(), json!(result.applied.is_some()));
    }
    o.insert("note".into(), json!(note));
    J::Object(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_all_five_target_names() {
        assert_eq!(parse_target_id("youtube-voice").unwrap(), "youtube-voice");
        assert_eq!(parse_target_id("YOUTUBE").unwrap(), "youtube");
        assert_eq!(parse_target_id(" podcast ").unwrap(), "podcast");
        assert_eq!(parse_target_id("ACX").unwrap(), "acx");
        assert_eq!(parse_target_id("ebu-r128").unwrap(), "ebu-r128");
        assert!(parse_target_id("spotify").is_err());
    }

    #[test]
    fn enforces_breath_reduction_db_range() {
        let mut args = Args::new();
        args.insert("db".into(), json!(-10.0));
        assert_eq!(
            req_f32_range(&args, "db", MIN_BREATH_DB, MAX_BREATH_DB).unwrap(),
            -10.0
        );
        args.insert("db".into(), json!(-20.0));
        assert_eq!(
            req_f32_range(&args, "db", MIN_BREATH_DB, MAX_BREATH_DB).unwrap(),
            -20.0
        );
        args.insert("db".into(), json!(-3.0));
        assert_eq!(
            req_f32_range(&args, "db", MIN_BREATH_DB, MAX_BREATH_DB).unwrap(),
            -3.0
        );
        for bad in [-20.1, -2.9, 0.0, 5.0] {
            args.insert("db".into(), json!(bad));
            assert!(req_f32_range(&args, "db", MIN_BREATH_DB, MAX_BREATH_DB).is_err());
        }
    }
}
