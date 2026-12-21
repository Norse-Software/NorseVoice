//! Recording Studio teleprompter script and line-take MCP tools (Part 3, D17.19, D17.29).

use crate::NorseVoiceMcp;
use crate::studio::opt_str_arg;
use crate::tools::{Args, Conn, missing, ok_json, read_only, str_arg, tool, unexpected, write};
use nv_ipc::{
    FollowState, LineTakesGroup, PrompterMode, PrompterState, Request, Response, StudioCaller,
    StudioScript, StudioTransportState,
};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Value as J, json};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Minimum teleprompter WPM (from `nv_script::prompter::MIN_WPM` / research 05 §7.3).
const MIN_WPM: u16 = 90;
/// Maximum teleprompter WPM (from `nv_script::prompter::MAX_WPM` / research 05 §7.3).
const MAX_WPM: u16 = 220;

/// Teleprompter script and line-take tools.
pub(crate) fn tool_list() -> Vec<Tool> {
    vec![
        tool(
            "load_script",
            "Load a teleprompter script from inline text or a non-hidden .txt/.md regular file \
             inside $HOME (hidden components '.*', '..', and paths outside $HOME are refused). \
             Blocked while recording or paused (D17.29). Returns parsed lines, sections, word \
             count, and estimated duration.",
            json!({
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "Inline script text (.txt or .md style). Pass either \"text\" or \"path\", not both."
                    },
                    "path": {
                        "type": "string",
                        "description": "Path to a non-hidden .txt or .md regular file inside $HOME."
                    },
                    "one_line_per_row": {
                        "type": "boolean",
                        "description": "Optional: treat each non-empty row as one line without sentence splitting (default false)."
                    }
                }
            }),
            write(),
        ),
        tool(
            "get_script",
            "Read the currently loaded teleprompter script (title, sections, spoken lines with \
             ids and manual pause markers, word count, estimated duration) and prompter state.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "prompter_status",
            "Read the teleprompter's current status: whether a script is loaded, advance mode \
             (manual, fixed-speed, follow-voice), configured WPM, learned WPM, active line \
             index/id, word index, current line take number, voice activity (voice_active), \
             manual pause wait state (waiting_for_manual_pause), and visibility.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "prompter_set",
            "Update teleprompter mode (\"manual\", \"fixed-speed\", or \"follow-voice\"), speed \
             (90 to 220 WPM), 0-based line position, missing-lines-only queue (missing_only, \
             optionally evaluated against take), or visibility (visible). While recording, only \
             speed (wpm) and visibility may be changed; while paused, idle, or stopped, mode, \
             missing_only, and line position may also be changed. Counts as one write toward the \
             rate limit.",
            json!({
                "type": "object",
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["manual", "fixed-speed", "follow-voice"],
                        "description": "Teleprompter advance mode."
                    },
                    "wpm": {
                        "type": "integer",
                        "minimum": 90,
                        "maximum": 220,
                        "description": "Fixed/guiding reading speed in words per minute (90 to 220)."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "0-based script line index to jump to."
                    },
                    "visible": {
                        "type": "boolean",
                        "description": "Optional: show or hide the teleprompter view in the app."
                    },
                    "missing_only": {
                        "type": "boolean",
                        "description": "Optional: queue only script lines without a usable take (missing-lines mode)."
                    },
                    "take": {
                        "type": "string",
                        "description": "Optional take id used to evaluate missing lines when missing_only is true."
                    }
                }
            }),
            write(),
        ),
        tool(
            "prompter_prev_line",
            "Move the teleprompter back to the previous script line (also backs out of a manual \
             [pause] wait). Works while recording too, where the line is read again as a new take: \
             then use it only when the person asks, since they are reading from it. Counts as one \
             write toward the rate limit.",
            json!({ "type": "object", "properties": {} }),
            write(),
        ),
        tool(
            "list_line_takes",
            "List recorded attempts grouped per script line for a take, with take numbers, raw \
             frames, duration, and which attempt is currently chosen.",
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
            "choose_line_take",
            "Select which recorded attempt is active for one script line in a take, updating the \
             non-destructive cut list as one undoable assistant step. Blocked while recording.",
            json!({
                "type": "object",
                "properties": {
                    "take": {
                        "type": "string",
                        "description": "Take id from list_takes."
                    },
                    "line": {
                        "type": "string",
                        "description": "Script line id (for example \"L-1\") from list_line_takes or get_script."
                    },
                    "take_no": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-based take number to choose for this line."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version check to prevent conflicts with concurrent in-app edits."
                    }
                },
                "required": ["take", "line", "take_no"]
            }),
            write(),
        ),
        tool(
            "cut_unused_takes",
            "Cut every take of a script line that another take was chosen over, as one undoable \
             assistant step: the lines the person read again keep only their chosen take. A \
             recording does this itself when it stops, so use it for older takes, or after the \
             person asks for it again. Blocked while recording.",
            json!({
                "type": "object",
                "properties": {
                    "take": {
                        "type": "string",
                        "description": "Take id from list_takes."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version check to prevent conflicts with concurrent in-app edits."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
    ]
}

/// Dispatches a script or line-take tool call, returning `None` if `name` belongs elsewhere.
pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    args: &Args,
) -> Option<Result<CallToolResult, String>> {
    match name {
        "load_script" => Some(load_script(server, args)),
        "get_script" => Some(get_script(server)),
        "prompter_status" => Some(prompter_status(server)),
        "prompter_set" => Some(prompter_set(server, args)),
        "prompter_prev_line" => Some(prompter_prev_line(server)),
        "list_line_takes" => Some(list_line_takes(server, args)),
        "choose_line_take" => Some(choose_line_take(server, args)),
        "cut_unused_takes" => Some(cut_unused_takes(server, args)),
        _ => None,
    }
}

// -------------------------------------------------------------------------------------------------
// Shared recording-state & argument helpers (also used by cleanup.rs)
// -------------------------------------------------------------------------------------------------

/// Refuses mutations while Recording Studio is actively counting in, recording, or paused.
pub(crate) fn ensure_not_recording_or_paused(c: &mut Conn, action: &str) -> Result<(), String> {
    let status = match c.call(&Request::StudioStatus)? {
        Response::StudioStatus { status } => status,
        other => return Err(unexpected(&other)),
    };
    if matches!(
        status.state,
        StudioTransportState::Recording
            | StudioTransportState::CountIn
            | StudioTransportState::Paused
    ) {
        return Err(format!(
            "Nothing was changed: cannot {action} while recording is active or paused (D17.29). \
             Stop the recording first with record_stop."
        ));
    }
    Ok(())
}

pub(crate) fn opt_bool_arg(args: &Args, name: &str) -> Result<Option<bool>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("The argument {name:?} must be true or false.")),
    }
}

pub(crate) fn opt_u64_arg(args: &Args, name: &str) -> Result<Option<u64>, String> {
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

pub(crate) fn req_u64_min(args: &Args, name: &str, min: u64) -> Result<u64, String> {
    let v = opt_u64_arg(args, name)?.ok_or_else(|| missing(name))?;
    if v < min {
        return Err(format!(
            "The argument {name:?} must be at least {min} (got {v})."
        ));
    }
    Ok(v)
}

// -------------------------------------------------------------------------------------------------
// Tool implementations
// -------------------------------------------------------------------------------------------------

fn load_script(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let text = opt_str_arg(args, "text")?.map(str::to_owned);
    let raw_path = opt_str_arg(args, "path")?;
    let one_line_per_row = opt_bool_arg(args, "one_line_per_row")?.unwrap_or(false);

    let validated_path = match (&text, raw_path) {
        (Some(_), Some(_)) => {
            return Err("Pass either \"text\" or \"path\", not both.".into());
        }
        (None, None) => {
            return Err(
                "Pass either \"text\" (inline script) or \"path\" (a non-hidden .txt/.md file \
                 inside $HOME)."
                    .into(),
            );
        }
        (Some(_), None) => None,
        (None, Some(raw)) => Some(resolve_home_script_path(server, raw)?),
    };

    let mut c = Conn::open(server)?;
    ensure_not_recording_or_paused(&mut c, "load a new script")?;
    server.take_write()?;

    let (script, prompter) = match c.call(&Request::StudioLoadScript {
        text,
        path: validated_path,
        one_line_per_row,
        by: StudioCaller::Agent,
    })? {
        Response::StudioScript { script, prompter } => (script, prompter),
        other => return Err(unexpected(&other)),
    };

    let note = match &script {
        Some(s) => format!(
            "Loaded script with {} line(s) across {} section(s) ({} words, estimated {:.1} s).",
            s.lines.len(),
            s.sections.len(),
            s.total_words,
            s.estimated_secs
        ),
        None => "Cleared script from the teleprompter.".to_owned(),
    };
    Ok(ok_json(&script_response_json(
        script.as_ref(),
        &prompter,
        &note,
    )))
}

fn get_script(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let (script, prompter) = match c.call(&Request::StudioGetScript)? {
        Response::StudioScript { script, prompter } => (script, prompter),
        other => return Err(unexpected(&other)),
    };

    let note = match &script {
        Some(s) => format!(
            "Loaded script has {} line(s) in {} section(s) ({} words, estimated {:.1} s).",
            s.lines.len(),
            s.sections.len(),
            s.total_words,
            s.estimated_secs
        ),
        None => "No script is loaded in the teleprompter. Call load_script to load one.".to_owned(),
    };
    Ok(ok_json(&script_response_json(
        script.as_ref(),
        &prompter,
        &note,
    )))
}

fn prompter_status(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let state = match c.call(&Request::StudioPrompterStatus)? {
        Response::StudioPrompter { state } => state,
        other => return Err(unexpected(&other)),
    };
    let note = if state.loaded {
        format!(
            "Teleprompter is at line {} (take {}), {} WPM.",
            state.line_index, state.current_take_no, state.wpm
        )
    } else {
        "No script is loaded in the teleprompter.".to_owned()
    };
    Ok(ok_json(&prompter_json(&state, &note)))
}

fn prompter_set(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let mode = match opt_str_arg(args, "mode")? {
        Some(raw) => Some(parse_prompter_mode(raw)?),
        None => None,
    };
    let wpm = match opt_u64_arg(args, "wpm")? {
        Some(v) => {
            if !(u64::from(MIN_WPM)..=u64::from(MAX_WPM)).contains(&v) {
                return Err(format!(
                    "The argument \"wpm\" must be between {MIN_WPM} and {MAX_WPM} (got {v})."
                ));
            }
            Some(v as u16)
        }
        None => None,
    };
    let line = match opt_u64_arg(args, "line")? {
        Some(v) => Some(
            usize::try_from(v).map_err(|_| format!("The argument \"line\" ({v}) is too large."))?,
        ),
        None => None,
    };
    let visible = opt_bool_arg(args, "visible")?;
    let missing_only = opt_bool_arg(args, "missing_only")?;
    let take = opt_str_arg(args, "take")?
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if mode.is_none()
        && wpm.is_none()
        && line.is_none()
        && visible.is_none()
        && missing_only.is_none()
    {
        return Err(
            "Pass at least one of \"mode\", \"wpm\", \"line\", \"visible\", or \"missing_only\" \
             to update the teleprompter."
                .into(),
        );
    }

    let mut c = Conn::open(server)?;
    let status = match c.call(&Request::StudioStatus)? {
        Response::StudioStatus { status } => status,
        other => return Err(unexpected(&other)),
    };
    if matches!(
        status.state,
        StudioTransportState::Recording | StudioTransportState::CountIn
    ) && (mode.is_some() || line.is_some() || missing_only.is_some())
    {
        return Err(
            "Stop or pause the recording before changing teleprompter mode, missing-lines queue, \
             or line position."
                .into(),
        );
    }
    if let Some(idx) = line {
        let (script, _) = match c.call(&Request::StudioGetScript)? {
            Response::StudioScript { script, prompter } => (script, prompter),
            other => return Err(unexpected(&other)),
        };
        let Some(s) = script else {
            return Err("No script is loaded in the teleprompter. Call load_script first.".into());
        };
        if idx >= s.lines.len() {
            return Err(format!(
                "Line index {idx} is out of range: the loaded script has {} line(s) (0 to {}).",
                s.lines.len(),
                s.lines.len().saturating_sub(1)
            ));
        }
    }
    server.take_write()?;

    let state = match c.call(&Request::StudioPrompterSet {
        mode,
        wpm,
        line,
        visible,
        missing_only,
        take,
        by: StudioCaller::Agent,
    })? {
        Response::StudioPrompter { state } => state,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&prompter_json(
        &state,
        "Updated teleprompter state.",
    )))
}

fn prompter_prev_line(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let current = match c.call(&Request::StudioPrompterStatus)? {
        Response::StudioPrompter { state } => state,
        other => return Err(unexpected(&other)),
    };
    if !current.loaded {
        return Err("No script is loaded in the teleprompter. Call load_script first.".into());
    }

    server.take_write()?;
    let state = match c.call(&Request::StudioPrevLine {
        by: StudioCaller::Agent,
    })? {
        Response::StudioPrompter { state } => state,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&prompter_json(
        &state,
        "Moved teleprompter to the previous line.",
    )))
}

fn list_line_takes(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let mut c = Conn::open(server)?;
    let (resp_take, lines) = match c.call(&Request::StudioListLineTakes {
        take: take.to_owned(),
    })? {
        Response::StudioLineTakes { take, lines } => (take, lines),
        other => return Err(unexpected(&other)),
    };
    let rate = fetch_take_rate(&mut c, &resp_take);
    let total_attempts: usize = lines.iter().map(|g| g.takes.len()).sum();
    let note = if lines.is_empty() {
        format!("Take {resp_take:?} has no script line takes.")
    } else {
        format!(
            "Listed {total_attempts} recorded attempt(s) across {} script line(s) in {resp_take:?}.",
            lines.len()
        )
    };
    Ok(ok_json(&json!({
        "take": resp_take,
        "rate": rate,
        "line_count": lines.len(),
        "lines": lines.iter().map(|g| line_takes_group_json(g, rate)).collect::<Vec<_>>(),
        "note": note,
    })))
}

fn cut_unused_takes(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let expect_version = opt_u64_arg(args, "expect_version")?;
    let mut c = Conn::open(server)?;
    ensure_not_recording_or_paused(&mut c, "cut the unused takes")?;
    let detail = match c.call(&Request::StudioGetTake {
        take: take.to_owned(),
    })? {
        Response::StudioTake { take } => take,
        other => return Err(unexpected(&other)),
    };
    let unused = nv_ipc::UnusedTakes::of(&detail);
    if unused.ranges.is_empty() {
        return Err("The take has no unused takes of script lines left to cut.".into());
    }
    server.take_write()?;
    let applied = match c.call(&Request::StudioEditApply {
        take: take.to_owned(),
        ops: unused.ops(),
        by: StudioCaller::Agent,
        label: unused.label(),
        expect_version: expect_version.or(Some(detail.edits.version)),
    })? {
        Response::StudioEditApplied { applied, .. } => applied,
        other => return Err(unexpected(&other)),
    };
    let secs = |frames: u64| frames as f64 / f64::from(detail.summary.rate.max(1));
    let cut: u64 = unused.ranges.iter().map(|r| r.1 - r.0).sum();
    Ok(ok_json(&json!({
        "take": take,
        "takes_cut": unused.takes,
        "seconds_cut": secs(cut),
        "version": applied.version,
        "step": applied.step,
        "by": applied.by,
        "label": applied.label,
        "edited_frames": applied.edited_frames,
        "edited_duration_secs": secs(applied.edited_frames),
        "undoable": true,
        "note": "Kept only the chosen take of each script line, as one undoable assistant step.",
    })))
}

fn choose_line_take(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let line = str_arg(args, "line")?;
    let take_no_u64 = req_u64_min(args, "take_no", 1)?;
    let take_no = u32::try_from(take_no_u64)
        .map_err(|_| format!("The argument \"take_no\" ({take_no_u64}) is too large."))?;
    let expect_version = opt_u64_arg(args, "expect_version")?;

    let mut c = Conn::open(server)?;
    ensure_not_recording_or_paused(&mut c, "choose a line take")?;
    server.take_write()?;

    let (resp_take, applied) = match c.call(&Request::StudioSelectLineTake {
        take: take.to_owned(),
        line: line.to_owned(),
        take_no,
        by: StudioCaller::Agent,
        expect_version,
    })? {
        Response::StudioEditApplied { take, applied } => (take, applied),
        other => return Err(unexpected(&other)),
    };
    let rate = fetch_take_rate(&mut c, &resp_take);
    let edited_duration_secs = rate
        .filter(|&r| r > 0)
        .map(|r| applied.edited_frames as f64 / f64::from(r));

    Ok(ok_json(&json!({
        "take": resp_take,
        "line": line,
        "take_no": take_no,
        "version": applied.version,
        "step": applied.step,
        "by": applied.by,
        "label": applied.label,
        "edited_frames": applied.edited_frames,
        "edited_duration_secs": edited_duration_secs,
        "undoable": true,
        "note": format!(
            "Selected take {take_no} for line {line:?} in {resp_take:?} as one undoable assistant step."
        ),
    })))
}

// -------------------------------------------------------------------------------------------------
// Path safety & parsing helpers
// -------------------------------------------------------------------------------------------------

fn resolve_home_script_path(server: &NorseVoiceMcp, raw: &str) -> Result<PathBuf, String> {
    let home = match server.home_dir() {
        Some(h) => h.to_path_buf(),
        None => std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                "Cannot load a script by path because HOME is not set. Pass \"text\" directly \
                 instead."
                    .to_owned()
            })?,
    };
    validate_home_script_path_in(&home, raw)
}

/// Validates that `raw` names an existing, non-hidden `.txt`/`.md` regular file inside `home`.
///
/// Rejects `..` components, hidden `.*` components inside `home`, symlinks escaping `home` or
/// pointing to hidden files, non-regular files, and paths outside `home`.
pub(crate) fn validate_home_script_path_in(home: &Path, raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("The argument \"path\" is empty; give a .txt or .md path inside $HOME.".into());
    }
    if trimmed.contains('\0') {
        return Err("Script path contains an invalid null byte.".into());
    }

    let raw_path = Path::new(trimmed);
    if raw_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(
            "Script path was refused: '..' parent directory components are not allowed.".into(),
        );
    }

    let candidate = if trimmed == "~" {
        return Err(
            "Script path must point to a .txt or .md file inside $HOME, not $HOME itself.".into(),
        );
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        let rest_path = Path::new(rest);
        if rest_path.is_absolute() {
            return Err("Script path after '~/' must be relative.".into());
        }
        home.join(rest_path)
    } else if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        return Err(
            "Script path must be an absolute path inside $HOME (or start with '~/').".into(),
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
            "Script file {trimmed:?} could not be accessed: {e}. Check that it is an existing \
             non-hidden .txt or .md file inside $HOME."
        )
    })?;

    let rel = canon_file.strip_prefix(&canon_home).map_err(|_| {
        format!(
            "Script path {trimmed:?} was refused: it resolves outside $HOME ({}). Choose a \
             non-hidden .txt or .md file inside $HOME, or pass \"text\" directly.",
            canon_home.display()
        )
    })?;

    reject_hidden_components(rel)?;

    let meta = fs::metadata(&canon_file)
        .map_err(|e| format!("Could not inspect script file {trimmed:?}: {e}."))?;
    if !meta.is_file() {
        return Err(format!(
            "Script path {trimmed:?} was refused: it must be a regular file."
        ));
    }

    let ext_ok = canon_file
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "txt" | "md" | "markdown"));
    if !ext_ok {
        return Err(format!(
            "Script path {trimmed:?} was refused: script files must have a .txt or .md extension."
        ));
    }

    Ok(canon_file)
}

fn reject_hidden_components(rel: &Path) -> Result<(), String> {
    for comp in rel.components() {
        if let Component::Normal(part) = comp
            && part.to_string_lossy().starts_with('.')
        {
            return Err(
                "Script path was refused: hidden files and directories ('.*') are not allowed."
                    .into(),
            );
        }
    }
    Ok(())
}

fn parse_prompter_mode(raw: &str) -> Result<PrompterMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "manual" => Ok(PrompterMode::Manual),
        "fixed-speed" | "fixed_speed" => Ok(PrompterMode::FixedSpeed),
        "follow-voice" | "follow_voice" => Ok(PrompterMode::FollowVoice),
        _ => Err(format!(
            "Invalid teleprompter mode {raw:?}. Valid modes are: \"manual\", \"fixed-speed\", \
             \"follow-voice\"."
        )),
    }
}

// -------------------------------------------------------------------------------------------------
// JSON serialization helpers
// -------------------------------------------------------------------------------------------------

fn prompter_json(state: &PrompterState, note: &str) -> J {
    let follow_note = (state.mode == PrompterMode::FollowVoice && state.follow_on_cpu)
        .then_some("Runs on CPU, may lag");
    json!({
        "loaded": state.loaded,
        "mode": state.mode,
        "wpm": state.wpm,
        "learned_wpm": state.learned_wpm,
        "line_index": state.line_index,
        "line_id": state.line_id,
        "word_index": state.word_index,
        "current_take_no": state.current_take_no,
        "waiting_for_manual_pause": state.waiting_for_manual_pause,
        "voice_active": state.voice_active,
        "following_state": state.follow_state,
        "follow_state": state.follow_state,
        "lagging": state.follow_state == FollowState::Lagging,
        "follow_on_cpu": state.follow_on_cpu,
        "follow_note": follow_note,
        "visible": state.visible,
        "missing_only": state.missing_only,
        "note": note,
    })
}

fn script_response_json(script: Option<&StudioScript>, prompter: &PrompterState, note: &str) -> J {
    match script {
        Some(s) => json!({
            "loaded": true,
            "title": s.title,
            "path": s.path,
            "sections": s.sections,
            "lines": s.lines,
            "line_count": s.lines.len(),
            "section_count": s.sections.len(),
            "total_words": s.total_words,
            "estimated_secs": s.estimated_secs,
            "prompter": prompter,
            "note": note,
        }),
        None => json!({
            "loaded": false,
            "title": J::Null,
            "path": J::Null,
            "sections": [],
            "lines": [],
            "line_count": 0,
            "section_count": 0,
            "total_words": 0,
            "estimated_secs": 0.0,
            "prompter": prompter,
            "note": note,
        }),
    }
}

fn fetch_take_rate(c: &mut Conn, take: &str) -> Option<u32> {
    match c.call(&Request::StudioGetTake {
        take: take.to_owned(),
    }) {
        Ok(Response::StudioTake { take }) => Some(take.summary.rate),
        _ => None,
    }
}

fn line_takes_group_json(g: &LineTakesGroup, rate: Option<u32>) -> J {
    let takes: Vec<J> = g
        .takes
        .iter()
        .map(|t| {
            let from_secs = rate
                .filter(|&r| r > 0)
                .map(|r| t.from_frame as f64 / f64::from(r));
            let to_secs = rate
                .filter(|&r| r > 0)
                .map(|r| t.to_frame as f64 / f64::from(r));
            json!({
                "take_no": t.take_no,
                "from_frame": t.from_frame,
                "to_frame": t.to_frame,
                "from_secs": from_secs,
                "to_secs": to_secs,
                "duration_secs": t.duration_secs,
                "chosen": t.chosen,
            })
        })
        .collect();
    json!({
        "line_id": g.line_id,
        "line_index": g.line_index,
        "text": g.text,
        "takes": takes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "nv-mcp-script-unit-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn validates_home_script_paths_and_rejects_hidden_traversal_and_outside() {
        let root = temp_dir("paths");
        let home = root.join("home");
        let outside = root.join("outside");
        fs::create_dir_all(home.join("scripts")).unwrap();
        fs::create_dir_all(home.join(".hidden_dir")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let valid_md = home.join("scripts/episode1.md");
        let valid_txt = home.join("notes.txt");
        let hidden_file = home.join(".secret.txt");
        let nested_hidden = home.join(".hidden_dir/script.md");
        let outside_file = outside.join("external.txt");
        let bad_ext = home.join("scripts/run.sh");

        fs::write(&valid_md, "# Intro\nHello world.\n").unwrap();
        fs::write(&valid_txt, "Line one.\n").unwrap();
        fs::write(&hidden_file, "secret").unwrap();
        fs::write(&nested_hidden, "secret").unwrap();
        fs::write(&outside_file, "outside").unwrap();
        fs::write(&bad_ext, "#!/bin/sh\n").unwrap();

        assert_eq!(
            validate_home_script_path_in(&home, valid_md.to_str().unwrap()).unwrap(),
            fs::canonicalize(&valid_md).unwrap()
        );
        assert_eq!(
            validate_home_script_path_in(&home, "~/notes.txt").unwrap(),
            fs::canonicalize(&valid_txt).unwrap()
        );

        assert!(validate_home_script_path_in(&home, hidden_file.to_str().unwrap()).is_err());
        assert!(validate_home_script_path_in(&home, nested_hidden.to_str().unwrap()).is_err());
        assert!(validate_home_script_path_in(&home, "~/.secret.txt").is_err());
        assert!(validate_home_script_path_in(&home, outside_file.to_str().unwrap()).is_err());
        assert!(
            validate_home_script_path_in(&home, "~/scripts/../../outside/external.txt").is_err()
        );
        assert!(
            validate_home_script_path_in(
                &home,
                &format!("{}/../outside/external.txt", home.display())
            )
            .is_err()
        );
        assert!(validate_home_script_path_in(&home, "scripts/episode1.md").is_err());
        assert!(
            validate_home_script_path_in(&home, home.join("scripts").to_str().unwrap()).is_err()
        );
        assert!(validate_home_script_path_in(&home, bad_ext.to_str().unwrap()).is_err());

        #[cfg(unix)]
        {
            let escape_link = home.join("escape.txt");
            std::os::unix::fs::symlink(&outside_file, &escape_link).unwrap();
            assert!(validate_home_script_path_in(&home, escape_link.to_str().unwrap()).is_err());

            let hidden_link = home.join("alias.txt");
            std::os::unix::fs::symlink(&hidden_file, &hidden_link).unwrap();
            assert!(validate_home_script_path_in(&home, hidden_link.to_str().unwrap()).is_err());

            // Symlinked $HOME: canonicalized $HOME prefix with a hidden dir symlink inside it
            // pointing to a visible file must still be rejected.
            let real_home = root.join("real_home");
            let home_link = root.join("home_link");
            fs::create_dir_all(real_home.join("visible")).unwrap();
            fs::create_dir_all(real_home.join(".secret_dir")).unwrap();
            let real_visible = real_home.join("visible/script.md");
            fs::write(&real_visible, "# Visible\nHello.\n").unwrap();
            let hidden_dir_symlink = real_home.join(".secret_dir/alias.md");
            std::os::unix::fs::symlink(&real_visible, &hidden_dir_symlink).unwrap();
            std::os::unix::fs::symlink(&real_home, &home_link).unwrap();

            assert!(
                validate_home_script_path_in(&home_link, hidden_dir_symlink.to_str().unwrap())
                    .is_err()
            );
            assert!(
                validate_home_script_path_in(
                    &home_link,
                    &format!("{}/.secret_dir/alias.md", home_link.display())
                )
                .is_err()
            );
            assert_eq!(
                validate_home_script_path_in(&home_link, real_visible.to_str().unwrap()).unwrap(),
                fs::canonicalize(&real_visible).unwrap()
            );
            assert_eq!(
                validate_home_script_path_in(&home_link, "~/visible/script.md").unwrap(),
                fs::canonicalize(&real_visible).unwrap()
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_prompter_modes() {
        assert_eq!(parse_prompter_mode("manual").unwrap(), PrompterMode::Manual);
        assert_eq!(
            parse_prompter_mode("fixed-speed").unwrap(),
            PrompterMode::FixedSpeed
        );
        assert_eq!(
            parse_prompter_mode("FOLLOW_VOICE").unwrap(),
            PrompterMode::FollowVoice
        );
        assert!(parse_prompter_mode("auto").is_err());
    }
}
