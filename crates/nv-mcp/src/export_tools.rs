//! Recording Studio bounded export MCP tools (Part 3, D17.29).
//!
//! Enforces D17.29 folder bounds: an assistant may export only to the take's own `Export/` folder
//! or to a directory already approved/used by the person in the app (`StudioExportKnownDirs`,
//! exact match: no subfolders), and never overwrites existing files.

use crate::NorseVoiceMcp;
use crate::limits;
use crate::studio::opt_str_arg;
use crate::tools::{Args, Conn, ok_json, read_only, str_arg, tool, unexpected, write};
use nv_ipc::{
    ExportConflictPolicy, ExportFrameRange, ExportJobStatus, ExportPresetSummary,
    ExportTrackSelection, ExportWhat, Request, Response, StudioCaller, StudioTransportState,
};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Value as J, json};
use std::path::Path;

/// Part 3 export tools.
pub(crate) fn tool_list() -> Vec<Tool> {
    vec![
        tool(
            "list_export_presets",
            "List available export presets (id, name, format, extension, lossy, whether FFmpeg \
             is required, availability, loudness target in LUFS, and settings summary).",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "export_take",
            "Start a background export job for a stopped take (whole mix, per track, per chapter, or per script line) \
             and return its job id and target directory. Safety (D17.29): may write ONLY to the \
             take's Export/ folder or a directory previously used/approved by the person in Norse \
             Voice (exact folder; its subfolders and hidden folders do not count); never arbitrary folders, and never overwrites existing files.",
            json!({
                "type": "object",
                "properties": {
                    "take": {
                        "type": "string",
                        "description": "Take id of a stopped take."
                    },
                    "preset": {
                        "type": "string",
                        "description": "Export preset id or name from list_export_presets (for example \"youtube-voice-wav\")."
                    },
                    "what": {
                        "type": "string",
                        "enum": ["mix", "tracks", "parts", "chapters", "lines"],
                        "description": "What to export: \"mix\" (single mixed file), \"tracks\" (one per raw track), \"parts\" / \"chapters\" (one file per chapter; a take without chapters uses the headings of its script), or \"lines\" (one small file per script line of a take recorded with the teleprompter: the chosen take of each, all with the same loudness gain)."
                    },
                    "folder": {
                        "type": "string",
                        "description": "Optional destination folder. Must be the take's Export/ folder or a folder previously approved by the person in Norse Voice; defaults to the take's Export/ folder."
                    },
                    "tracks": {
                        "oneOf": [
                            { "type": "string" },
                            { "type": "array", "items": { "type": "string" } }
                        ],
                        "description": "Optional track name(s) from get_take. With what=\"tracks\": only those tracks, one file each; otherwise the named tracks are summed into the output. Default: all voice tracks."
                    },
                    "edited": {
                        "type": "boolean",
                        "description": "Whether to apply the non-destructive edit list (default true). false exports Original: the raw recording, without edits and without Enhance."
                    },
                    "enhanced": {
                        "type": "boolean",
                        "description": "Export the Enhanced version: the edits plus the Enhance version of each track that has one (default false: Edited is the edits on the raw tracks, without Enhance). Only for a take that has been through enhance_take; needs edited true."
                    },
                    "base_name": {
                        "type": "string",
                        "description": "Optional custom base file name (without extension)."
                    },
                    "conflict": {
                        "type": "string",
                        "enum": ["keep-both"],
                        "description": "Collision policy (only \"keep-both\" is permitted for the assistant; \"replace\" is refused)."
                    },
                    "split_at_pauses": {
                        "type": "boolean",
                        "description": "Split output into separate files at recorded pause seams (default false)."
                    },
                    "chapter_timestamps": {
                        "type": "boolean",
                        "description": "Write a YouTube-ready \"<name> - chapters.txt\" timestamps file alongside exported audio when chapters exist (default false)."
                    },
                    "from_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional inclusive start frame for range export (must be paired with to_frame)."
                    },
                    "to_frame": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional exclusive end frame for range export (must be paired with from_frame)."
                    }
                },
                "required": ["take", "preset", "what"]
            }),
            write(),
        ),
        tool(
            "export_status",
            "Read progress, current stage, created files, loudness report, or error for an \
             export job.",
            json!({
                "type": "object",
                "properties": {
                    "job": {
                        "type": "string",
                        "description": "Export job id returned by export_take (\"job_id\" is accepted as an alias)."
                    }
                },
                "required": ["job"]
            }),
            read_only(),
        ),
        tool(
            "export_cancel",
            "Cancel a running export job and wait cleanly for its worker thread to exit.",
            json!({
                "type": "object",
                "properties": {
                    "job": {
                        "type": "string",
                        "description": "Export job id returned by export_take (\"job_id\" is accepted as an alias)."
                    }
                },
                "required": ["job"]
            }),
            write(),
        ),
    ]
}

/// Dispatches a Part 3 export tool call, returning `None` if `name` belongs elsewhere.
pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    args: &Args,
) -> Option<Result<CallToolResult, String>> {
    match name {
        "list_export_presets" => Some(list_export_presets(server)),
        "export_take" => Some(export_take(server, args)),
        "export_status" => Some(export_status(server, args)),
        "export_cancel" => Some(export_cancel(server, args)),
        _ => None,
    }
}

fn list_export_presets(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let presets = match c.call(&Request::StudioExportPresets)? {
        Response::StudioExportPresets { presets } => presets,
        other => return Err(unexpected(&other)),
    };
    let rendered: Vec<J> = presets.iter().map(export_preset_json).collect();
    Ok(ok_json(&json!({
        "presets": rendered,
        "note": "Pass a preset \"id\" (or \"name\") to export_take.",
    })))
}

fn export_take(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let preset_arg = str_arg(args, "preset")?;
    let what = parse_export_what(str_arg(args, "what")?)?;
    let folder_arg = opt_str_arg(args, "folder")?;
    let edited = opt_bool_arg(args, "edited")?.unwrap_or(true);
    let enhanced = opt_bool_arg(args, "enhanced")?.unwrap_or(false);
    if enhanced && !edited {
        return Err(
            "enhanced is the edited take with Enhance; it cannot be combined with edited: false \
             (Original)."
                .into(),
        );
    }
    let base_name = opt_str_arg(args, "base_name")?.map(str::to_owned);
    let conflict = parse_conflict_arg(opt_str_arg(args, "conflict")?)?;
    let split_at_pauses = opt_bool_arg(args, "split_at_pauses")?.unwrap_or(false);
    let chapter_timestamps = opt_bool_arg(args, "chapter_timestamps")?.unwrap_or(false);
    let range = parse_range_args(args)?;
    let tracks = parse_tracks_arg(args, what)?;

    let mut c = Conn::open(server)?;

    let status = match c.call(&Request::StudioStatus)? {
        Response::StudioStatus { status } => status,
        other => return Err(unexpected(&other)),
    };
    if status.take_id.as_deref() == Some(take)
        && matches!(
            status.state,
            StudioTransportState::Recording
                | StudioTransportState::CountIn
                | StudioTransportState::Paused
        )
    {
        return Err("Stop the recording before exporting this take.".into());
    }

    let detail = match c.call(&Request::StudioGetTake {
        take: take.to_owned(),
    })? {
        Response::StudioTake { take } => take,
        other => return Err(unexpected(&other)),
    };
    let take_export_dir = detail.summary.path.join("Export");

    let presets = match c.call(&Request::StudioExportPresets)? {
        Response::StudioExportPresets { presets } => presets,
        other => return Err(unexpected(&other)),
    };
    let preset = resolve_export_preset(&presets, preset_arg)?;

    let target_dir = match folder_arg {
        Some(raw) => {
            let known_dirs = match c.call(&Request::StudioExportKnownDirs)? {
                Response::StudioExportDirs { dirs } => dirs,
                other => return Err(unexpected(&other)),
            };
            let validated =
                limits::check_export_folder(Path::new(raw), &take_export_dir, &known_dirs)?;
            Some(validated)
        }
        None => None,
    };

    server.take_write()?;
    let job = match c.call(&Request::StudioExportStart {
        take: take.to_owned(),
        preset: Some(preset.id),
        format: None,
        what,
        target_dir,
        edited,
        by: StudioCaller::Agent,
        base_name,
        conflict: Some(conflict),
        tracks,
        range,
        split_at_pauses,
        loudness_override: None,
        chapter_timestamps,
        enhanced,
    })? {
        Response::StudioExportJob { job } => job,
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&export_job_json(
        &job,
        "Started background export job (existing files are never overwritten; collisions get a \
         numbered suffix). Call export_status with \"job\" to follow progress.",
    )))
}

fn export_status(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let job_id = job_arg(args)?;
    let mut c = Conn::open(server)?;
    let job = match c.call(&Request::StudioExportStatus {
        job_id: job_id.to_owned(),
    })? {
        Response::StudioExportJob { job } => job,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&export_job_json(&job, "Read export job status.")))
}

fn export_cancel(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let job_id = job_arg(args)?;
    let mut c = Conn::open(server)?;
    server.take_write()?;
    let job = match c.call(&Request::StudioExportCancel {
        job_id: job_id.to_owned(),
    })? {
        Response::StudioExportJob { job } => job,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&export_job_json(
        &job,
        "Requested export job cancellation.",
    )))
}

// -------------------------------------------------------------------------------------------------
// Helpers & JSON serialization
// -------------------------------------------------------------------------------------------------

fn job_arg(args: &Args) -> Result<&str, String> {
    if args.get("job").is_some_and(|v| !v.is_null()) {
        str_arg(args, "job")
    } else if args.get("job_id").is_some_and(|v| !v.is_null()) {
        str_arg(args, "job_id")
    } else {
        str_arg(args, "job")
    }
}

fn opt_bool_arg(args: &Args, name: &str) -> Result<Option<bool>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("The argument {name:?} must be true or false.")),
    }
}

fn opt_u64_arg(args: &Args, name: &str) -> Result<Option<u64>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("The argument {name:?} must be a non-negative integer.")),
        Some(_) => Err(format!(
            "The argument {name:?} must be a non-negative integer."
        )),
    }
}

fn parse_conflict_arg(raw: Option<&str>) -> Result<ExportConflictPolicy, String> {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("keep-both") | Some("keep_both") => Ok(ExportConflictPolicy::KeepBoth),
        Some("replace") | Some("overwrite") => Err(
            "Refused: the assistant cannot overwrite existing export files (use \"keep-both\")."
                .into(),
        ),
        Some(other) => Err(format!(
            "Invalid conflict policy {other:?}. Only \"keep-both\" is permitted."
        )),
    }
}

fn parse_range_args(args: &Args) -> Result<Option<ExportFrameRange>, String> {
    let from = opt_u64_arg(args, "from_frame")?;
    let to = opt_u64_arg(args, "to_frame")?;
    match (from, to) {
        (None, None) => Ok(None),
        (Some(from_frame), Some(to_frame)) => Ok(Some(ExportFrameRange {
            from_frame,
            to_frame,
        })),
        _ => Err("Provide both \"from_frame\" and \"to_frame\" when exporting a range.".into()),
    }
}

fn parse_tracks_arg(args: &Args, what: ExportWhat) -> Result<Option<ExportTrackSelection>, String> {
    match args.get("tracks") {
        None | Some(J::Null) => Ok(None),
        Some(J::String(name)) => Ok(Some(ExportTrackSelection::Track(name.clone()))),
        Some(J::Array(items)) => {
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                let s = item
                    .as_str()
                    .ok_or_else(|| "Each entry in \"tracks\" must be a string.".to_owned())?;
                names.push(s.to_owned());
            }
            Ok(Some(match what {
                ExportWhat::Tracks => ExportTrackSelection::PerTrack(names),
                ExportWhat::Mix | ExportWhat::Parts | ExportWhat::Lines => {
                    ExportTrackSelection::Sum(names)
                }
            }))
        }
        Some(_) => Err("The argument \"tracks\" must be a track name or array of names.".into()),
    }
}

fn parse_export_what(raw: &str) -> Result<ExportWhat, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mix" => Ok(ExportWhat::Mix),
        "tracks" => Ok(ExportWhat::Tracks),
        "parts" | "chapters" => Ok(ExportWhat::Parts),
        "lines" => Ok(ExportWhat::Lines),
        _ => Err(format!(
            "Invalid export scope {raw:?}. Use \"mix\", \"tracks\", \"parts\", \"chapters\", or \"lines\"."
        )),
    }
}

fn resolve_export_preset(
    presets: &[ExportPresetSummary],
    wanted: &str,
) -> Result<ExportPresetSummary, String> {
    let key = wanted.trim();
    if let Some(found) = presets
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(key) || p.name.eq_ignore_ascii_case(key))
    {
        if !found.available {
            return Err(format!(
                "Export preset {:?} ({}) is not available on this system (requires FFmpeg).",
                found.name, found.id
            ));
        }
        return Ok(found.clone());
    }
    let ids: Vec<&str> = presets.iter().map(|p| p.id.as_str()).collect();
    Err(format!(
        "Unknown export preset {wanted:?}. Available presets: {}.",
        ids.join(", ")
    ))
}

fn export_preset_json(p: &ExportPresetSummary) -> J {
    json!({
        "id": p.id,
        "name": p.name,
        "format": p.format,
        "extension": p.extension,
        "lossy": p.lossy,
        "needs_ffmpeg": p.needs_ffmpeg,
        "available": p.available,
        "per_track": p.per_track,
        "target_lufs_stereo": p.target_lufs_stereo,
        "target_lufs_mono": p.target_lufs_mono,
        "ceiling_dbtp": p.ceiling_dbtp,
        "settings_summary": p.settings_summary,
    })
}

fn export_job_json(job: &ExportJobStatus, note: &str) -> J {
    json!({
        "job": job.job_id,
        "job_id": job.job_id,
        "take": job.take,
        "preset": job.preset,
        "format": job.format,
        "what": job.what,
        "target_dir": job.target_dir,
        "edited": job.edited,
        "state": job.state,
        "stage": job.stage,
        "fraction": job.fraction,
        "files_planned": job.files_planned,
        "files": job.files,
        "chapter_timestamps_file": job.chapter_timestamps_file,
        "error": job.error,
        "note": note,
    })
}
