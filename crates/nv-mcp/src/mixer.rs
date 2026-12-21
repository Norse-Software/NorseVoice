//! Recording Studio real-time mixer and voice preset MCP tools (Part 2, D17.6, D17.25, D17.29).

use crate::NorseVoiceMcp;
use crate::limits;
use crate::script::opt_bool_arg;
use crate::studio::{bool_arg, opt_f32_range, opt_str_arg, opt_u32_range};
use crate::tools::{Args, Conn, missing, ok_json, read_only, str_arg, tool, unexpected, write};
use nv_ipc::{
    MixerChannelMeters, MixerChannelState, MixerParam, MixerParamValue, MixerSlot, MixerStage,
    MixerState, Request, Response, StudioCaller, StudioTransportState, VoicePresetSummary,
};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Map, Value as J, json};

/// Part 2 studio mixer and voice preset tools.
pub(crate) fn tool_list() -> Vec<Tool> {
    vec![
        tool(
            "mixer_get",
            "Read the studio mixer state: input channel strips, active A/B slots, active voice \
             presets, per-channel latency, whether software strip processing is allowed (PodMic \
             USB disables software strips per D17.6), mix-bus limiter parameters, parameter \
             metadata (min, max, step, unit, scale, writable, max_step_per_call), undo/redo \
             availability, and whether assistant mixer changes during recording are allowed.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "mixer_meters",
            "Read the studio mixer meters: per channel peak_db, rms_db, momentary and \
             short-term LUFS (lufs_m, lufs_s) and gain reduction per processing block (pop \
             guard, gate, compressor, de-esser). While a take with a Mix track records, the \
             \"mix\" entry is measured by the audio engine on what it writes to Mix.wav (pan, \
             soundboard, mix fader and mix limiter included; \"estimated\": false), with lufs_i \
             (integrated loudness of the take's mix so far) and mix_limiter_db (gain reduction \
             of the limiter on Mix.wav). Otherwise the mix entry is estimated from the loudest \
             audible channel and the faders (\"estimated\": true, lufs_i null; pan, limiter and \
             soundboard not in it; mix_limiter_db is then the limiter on what is heard). \
             noise_floor_db and voice_activity_pct are always null: the service does not \
             measure them live.",
            json!({
                "type": "object",
                "properties": {
                    "seconds": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 30,
                        "description": "Sum up the last N seconds instead of the latest values: highest peak, energy average of rms_db and LUFS, deepest gain reduction. The service keeps this window only while it is asked for (from the first call with seconds until a minute after the last), so the first call returns the latest values; call again after N seconds."
                    }
                }
            }),
            read_only(),
        ),
        tool(
            "mixer_set",
            "Adjust one mixer parameter on a channel strip (or \"mix\" for mix-limiter.*). \
             Enforces small steps (max_step_per_call: at most 6 dB, or 10% of range for other \
             units) and the rate limit of 5 writes/sec. Blocked during active recording by \
             default (D17.29), and refused on PodMic USB software strips (D17.6). Recorded as \
             one undoable assistant step.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Channel id from mixer_get (for example \"sim-wireless-micro\" or \"pw:...\"), or \"mix\" for the mix limiter."
                    },
                    "block": {
                        "type": "string",
                        "description": "Optional DSP stage/block name (for example \"voice-eq\", \"high-pass\", \"gate\", \"compressor\", \"de-esser\", \"denoise\", \"body\", \"shine\", \"pop-guard\", \"trim\", or \"mix-limiter\"). May be omitted when \"param\" already has \"<stage>.<key>\"."
                    },
                    "param": {
                        "type": "string",
                        "description": "Parameter id from mixer_get (for example \"voice-eq.presence\") or key within \"block\" (for example \"presence\")."
                    },
                    "value": {
                        "type": ["number", "boolean", "string"],
                        "description": "New value: a number, a numeric string with unit (for example \"3 dB\"), or true/false for switches."
                    }
                },
                "required": ["channel", "param", "value"]
            }),
            write(),
        ),
        tool(
            "mixer_set_many",
            "Adjust multiple mixer parameters on one channel strip (or \"mix\") atomically as ONE \
             undoable step labeled \"Assistant\" (or optional \"label\"). Pre-checks every \
             parameter against small-step limits (<= 6 dB, or 10% of range for other units), \
             PodMic USB rules (D17.6), and the recording lock before changing anything. Counts as \
             one write toward the rate limit.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Channel id from mixer_get, or \"mix\" for mix-limiter.* parameters."
                    },
                    "params": {
                        "type": "array",
                        "minItems": 1,
                        "description": "Non-empty list of { block?, param, value } objects to apply together.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "block": { "type": "string" },
                                "param": { "type": "string" },
                                "value": { "type": ["number", "boolean", "string"] }
                            },
                            "required": ["param", "value"]
                        }
                    },
                    "label": {
                        "type": "string",
                        "description": "Optional undo history label (defaults to \"Assistant\")."
                    }
                },
                "required": ["channel", "params"]
            }),
            write(),
        ),
        tool(
            "mixer_block",
            "Enable or disable a DSP processing stage on a channel strip (high-pass, pop-guard, \
             denoise/noise-reduction, gate, compressor, de-esser, voice-eq, body, shine) or \
             mix-limiter on \"mix\". Recorded as one undoable assistant step; blocked during \
             active recording by default and on PodMic USB software strips.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Channel id from mixer_get, or \"mix\" for \"mix-limiter\"."
                    },
                    "block": {
                        "type": "string",
                        "description": "DSP block name: \"high-pass\", \"pop-guard\", \"denoise\" (\"noise-reduction\"), \"gate\", \"compressor\", \"de-esser\", \"voice-eq\", \"body\", \"shine\", or \"mix-limiter\"."
                    },
                    "on": {
                        "type": "boolean",
                        "description": "true to enable the block, false to disable it."
                    }
                },
                "required": ["channel", "block", "on"]
            }),
            write(),
        ),
        tool(
            "mixer_preset",
            "Apply a built-in or saved voice preset to a channel strip in one write, as one \
             undoable assistant step. Built-in presets have fixed, safe values and skip the \
             per-parameter step limit. A saved (user) preset is held to the same step limit as \
             mixer_set (max_step_per_call) for every value it changes; if it would move a value \
             further, it is refused and the person can apply it in Norse Voice. Blocked during \
             active recording by default and on PodMic USB software strips.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Channel id from mixer_get (must allow software processing)."
                    },
                    "name": {
                        "type": "string",
                        "description": "Voice preset id or name from list_voice_presets (for example \"youtube-narration\")."
                    }
                },
                "required": ["channel", "name"]
            }),
            write(),
        ),
        tool(
            "list_voice_presets",
            "List all built-in and user-saved voice presets with id, name, description, values, \
             loudness target, and built_in flag.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "save_voice_preset",
            "Save a channel strip's current settings or explicit parameter \"values\" as a NEW \
             user voice preset on disk (at least one of \"channel\" or \"values\" is required). \
             Existing and built-in preset names are refused: overwriting a voice preset requires \
             confirmation by the person in Norse Voice.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Optional channel id from mixer_get whose current settings to save (or to bind when saving explicit values). Required unless \"values\" is provided."
                    },
                    "name": {
                        "type": "string",
                        "description": "A new voice preset name that does not already exist."
                    },
                    "values": {
                        "type": "array",
                        "minItems": 1,
                        "description": "Optional list of explicit { block?, param, value } settings to save without requiring a channel strip.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "block": { "type": "string" },
                                "param": { "type": "string" },
                                "value": { "type": ["number", "boolean", "string"] }
                            },
                            "required": ["param", "value"]
                        }
                    }
                },
                "required": ["name"]
            }),
            write(),
        ),
        tool(
            "mixer_ab",
            "Switch a channel strip between A and B comparison slots (\"a\" or \"b\") to compare \
             settings cleanly. Recorded as one undoable assistant step and subject to the \
             recording lock and rate limit.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Channel id from mixer_get."
                    },
                    "slot": {
                        "type": "string",
                        "enum": ["a", "b"],
                        "description": "Target comparison slot: \"a\" or \"b\"."
                    }
                },
                "required": ["channel", "slot"]
            }),
            write(),
        ),
        tool(
            "mixer_levels",
            "Move the fader, pan, mute or solo of one channel (or fader_db of \"mix\"). It changes \
             the recorded mix only: every channel's own track is always recorded as it is. A fader \
             moves at most 6 dB per call. A muted channel is missing from the mix, and a solo \
             mutes all the others, so tell the person. Recorded as one undoable assistant step; \
             respects the recording lock and counts as one write.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Channel id from mixer_get, or \"mix\" for the whole mix."
                    },
                    "fader_db": {
                        "type": "number", "minimum": -60, "maximum": 12,
                        "description": "New fader level in dB (0 is unity gain). Omit to leave the level alone."
                    },
                    "pan": {
                        "type": "number", "minimum": -1, "maximum": 1,
                        "description": "-1 is left, 0 the middle, 1 right."
                    },
                    "mute": { "type": "boolean", "description": "Leave the channel out of the mix." },
                    "solo": { "type": "boolean", "description": "Mix only the soloed channels." }
                },
                "required": ["channel"]
            }),
            write(),
        ),
        tool(
            "mixer_copy_ab",
            "Copy all strip settings from slot \"from\" (\"a\" or \"b\") to the other slot on a \
             channel strip as ONE undoable assistant step. Respects the recording lock and \
             PodMic USB rules (D17.6); counts as one write.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Channel id from mixer_get (must allow software processing)."
                    },
                    "from": {
                        "type": "string",
                        "enum": ["a", "b"],
                        "description": "Source A/B slot to copy from (\"a\" copies A to B; \"b\" copies B to A)."
                    }
                },
                "required": ["channel", "from"]
            }),
            write(),
        ),
        tool(
            "mixer_undo",
            "Undo the assistant's latest mixer change if it is at the top of the mixer undo \
             stack. Refuses if the latest change was made by the person.",
            json!({ "type": "object", "properties": {} }),
            write(),
        ),
    ]
}

/// Dispatches a Part 2 mixer tool call, returning `None` if `name` belongs elsewhere.
pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    args: &Args,
) -> Option<Result<CallToolResult, String>> {
    match name {
        "mixer_get" => Some(mixer_get(server)),
        "mixer_meters" => Some(mixer_meters(server, args)),
        "mixer_set" => Some(mixer_set(server, args)),
        "mixer_set_many" => Some(mixer_set_many(server, args)),
        "mixer_block" => Some(mixer_block(server, args)),
        "mixer_preset" => Some(mixer_preset(server, args)),
        "list_voice_presets" => Some(list_voice_presets(server)),
        "save_voice_preset" => Some(save_voice_preset(server, args)),
        "mixer_ab" => Some(mixer_ab(server, args)),
        "mixer_levels" => Some(mixer_levels(server, args)),
        "mixer_copy_ab" => Some(mixer_copy_ab(server, args)),
        "mixer_undo" => Some(mixer_undo(server)),
        _ => None,
    }
}

// -------------------------------------------------------------------------------------------------
// Read tools
// -------------------------------------------------------------------------------------------------

fn mixer_get(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let state = fetch_mixer_state(&mut c)?;
    let note = build_mixer_note(&state);
    Ok(ok_json(&mixer_state_json(&state, &note)))
}

fn mixer_meters(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let seconds = opt_u32_range(args, "seconds", 1, 30)?;
    let mut c = Conn::open(server)?;
    let channels = match c.call(&Request::StudioMixerMeters { seconds })? {
        Response::StudioMixerMeters { channels } => channels,
        other => return Err(unexpected(&other)),
    };
    let rendered: Vec<J> = channels.iter().map(mixer_meters_json).collect();
    let measured = channels
        .iter()
        .any(|m| m.channel == "mix" && mix_is_measured(m));
    let mut note = match seconds {
        Some(s) => format!(
            "Summed up over the last {s} s the service has kept (highest peak, energy average, \
             deepest gain reduction). The window starts at the first call with seconds, so the \
             first answer has only the latest values."
        ),
        None => String::from("The latest meters (not averaged)."),
    };
    note.push_str(if measured {
        " The mix entry is measured by the audio engine on the recorded Mix.wav (pan, \
         soundboard, fader and mix limiter included)."
    } else {
        " The mix entry is an estimate from the loudest audible channel and the faders, without \
         pan, the mix limiter or the soundboard: the engine measures the mix only while a take \
         with a Mix track records."
    });
    note.push_str(
        " noise_floor_db and voice_activity_pct are null: the service does not measure them live.",
    );
    Ok(ok_json(&json!({
        "channels": rendered,
        "note": note,
    })))
}

fn list_voice_presets(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let presets = fetch_voice_presets(&mut c)?;
    let rendered: Vec<J> = presets.iter().map(voice_preset_json).collect();
    Ok(ok_json(&json!({
        "presets": rendered,
        "note": "Use mixer_preset to apply one to a channel strip, or save_voice_preset to save a new user preset.",
    })))
}

// -------------------------------------------------------------------------------------------------
// Write tools
// -------------------------------------------------------------------------------------------------

fn mixer_set(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let channel = str_arg(args, "channel")?;
    let block = match opt_str_arg(args, "block")? {
        Some(b) => Some(b),
        None => opt_str_arg(args, "stage")?,
    };
    let raw_param = str_arg(args, "param")?;
    let raw_value = args.get("value").ok_or_else(|| missing("value"))?;

    let mut c = Conn::open(server)?;
    let state = fetch_mixer_state(&mut c)?;

    let (param_meta, software_allowed) = find_mixer_param(&state, channel, block, raw_param)?;
    limits::check_mixer_writable(param_meta, channel, software_allowed)?;
    let target = limits::resolve_mixer_value(param_meta, raw_value)?;
    limits::check_mixer_step(param_meta, target)?;
    ensure_recording_unlocked(&mut c, &state)?;

    server.take_write()?;
    let was = param_meta.value;
    let param_id = param_meta.id.clone();
    let unit = param_meta.unit;

    let (resp_channel, resp_param, stored, step_id) = match c.call(&Request::StudioMixerSet {
        channel: channel.to_owned(),
        param: param_id,
        value: target,
        by: StudioCaller::Agent,
    })? {
        Response::StudioMixerParamSet {
            channel,
            param,
            value,
            step_id,
        } => (channel, param, value, step_id),
        other => return Err(unexpected(&other)),
    };

    let note = format!(
        "{resp_param} on {resp_channel} is now {} (was {}).",
        limits::with_mixer_unit(stored, unit),
        limits::with_mixer_unit(was, unit),
    );
    Ok(ok_json(&json!({
        "channel": resp_channel,
        "param": resp_param,
        "value": clean_f32(stored),
        "was": clean_f32(was),
        "step_id": step_id,
        "undoable": step_id.is_some(),
        "note": note,
    })))
}

fn mixer_set_many(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let channel = str_arg(args, "channel")?;
    let label = opt_str_arg(args, "label")?.map(str::to_owned);
    let raw_items = match args.get("params") {
        Some(J::Array(arr)) if !arr.is_empty() => arr,
        Some(J::Array(_)) => {
            return Err(
                "Nothing was changed: \"params\" must contain at least 1 parameter.".into(),
            );
        }
        Some(_) => {
            return Err("The argument \"params\" must be a list of parameter objects.".into());
        }
        None => return Err(missing("params")),
    };

    let mut c = Conn::open(server)?;
    let state = fetch_mixer_state(&mut c)?;

    if channel != "mix" {
        let ch = find_input_channel(&state, channel, "setting mixer parameters")?;
        if !ch.software_processing_allowed {
            return Err(format!(
                "Parameters on {channel} were not changed: software channel-strip processing is \
                 disabled on PodMic USB (D17.6). Use set_setting for the device's own hardware \
                 controls, or channel \"mix\" for the mix limiter."
            ));
        }
    }

    let mut resolved = Vec::with_capacity(raw_items.len());
    for (idx, item) in raw_items.iter().enumerate() {
        let J::Object(obj) = item else {
            return Err(format!(
                "Item #{} in \"params\" must be a JSON object with \"param\" and \"value\".",
                idx + 1
            ));
        };
        let block = match opt_str_arg(obj, "block")? {
            Some(b) => Some(b),
            None => opt_str_arg(obj, "stage")?,
        };
        let raw_param = param_field_arg(obj)?;
        let raw_value = obj.get("value").ok_or_else(|| missing("value"))?;
        let (param_meta, software_allowed) = find_mixer_param(&state, channel, block, raw_param)?;
        limits::check_mixer_writable(param_meta, channel, software_allowed)?;
        let target = limits::resolve_mixer_value(param_meta, raw_value)?;
        limits::check_mixer_step(param_meta, target)?;
        resolved.push(MixerParamValue {
            id: param_meta.id.clone(),
            value: target,
        });
    }

    ensure_recording_unlocked(&mut c, &state)?;
    server.take_write()?;

    let count = resolved.len();
    let updated = match c.call(&Request::StudioMixerSetMany {
        channel: channel.to_owned(),
        params: resolved,
        label: label.clone(),
        by: StudioCaller::Agent,
    })? {
        Response::StudioMixerState { state } => state,
        other => return Err(unexpected(&other)),
    };

    let step_label = label.as_deref().unwrap_or("Assistant");
    let note = format!(
        "Applied {count} mixer parameter(s) on {channel} as one undoable step ({step_label:?})."
    );
    let mut out = match mixer_state_json(&updated, &note) {
        J::Object(m) => m,
        _ => unreachable!(),
    };
    out.insert("channel".into(), json!(channel));
    out.insert("applied_count".into(), json!(count));
    out.insert("undoable".into(), json!(true));
    Ok(ok_json(&J::Object(out)))
}

fn mixer_block(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let channel = str_arg(args, "channel")?;
    let raw_block = match opt_str_arg(args, "block")? {
        Some(b) => b,
        None => opt_str_arg(args, "stage")?.ok_or_else(|| missing("block"))?,
    };
    let on = bool_arg(args, "on")?;
    let stage = parse_mixer_stage(raw_block)?;

    if stage == MixerStage::Trim && !on {
        return Err(
            "Trim cannot be disabled; use mixer_set on \"trim.gain\" to set 0 dB instead.".into(),
        );
    }

    let mut c = Conn::open(server)?;
    let state = fetch_mixer_state(&mut c)?;
    validate_stage_target(&state, channel, stage)?;
    ensure_recording_unlocked(&mut c, &state)?;

    server.take_write()?;
    let (resp_channel, resp_param, stored, step_id) =
        match c.call(&Request::StudioMixerSetStage {
            channel: channel.to_owned(),
            stage,
            enabled: on,
            by: StudioCaller::Agent,
        })? {
            Response::StudioMixerParamSet {
                channel,
                param,
                value,
                step_id,
            } => (channel, param, value, step_id),
            other => return Err(unexpected(&other)),
        };

    let enabled = stored >= 0.5;
    Ok(ok_json(&json!({
        "channel": resp_channel,
        "block": stage,
        "enabled": enabled,
        "param": resp_param,
        "value": clean_f32(stored),
        "step_id": step_id,
        "undoable": step_id.is_some(),
        "note": format!(
            "{} on {resp_channel} is now {}.",
            stage_name(stage),
            if enabled { "on" } else { "off" }
        ),
    })))
}

fn mixer_preset(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let channel = str_arg(args, "channel")?;
    let preset = match opt_str_arg(args, "name")? {
        Some(n) => n,
        None => opt_str_arg(args, "preset")?.ok_or_else(|| missing("name"))?,
    };

    let mut c = Conn::open(server)?;
    let state = fetch_mixer_state(&mut c)?;
    let ch = find_input_channel(&state, channel, "applying a voice preset")?;
    if !ch.software_processing_allowed {
        return Err(format!(
            "Voice preset {preset:?} was not applied to {channel}: software strip processing is \
             disabled on PodMic USB (D17.6). Use apply_profile for hardware device settings instead."
        ));
    }
    let presets = fetch_voice_presets(&mut c)?;
    let Some(found) = presets
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(preset) || p.name.eq_ignore_ascii_case(preset))
    else {
        let ids: Vec<&str> = presets.iter().map(|p| p.id.as_str()).collect();
        return Err(format!(
            "No voice preset called {preset:?} was found. Available presets: {}.",
            ids.join(", ")
        ));
    };
    if !found.builtin {
        check_saved_preset_steps(ch, found)?;
    }
    ensure_recording_unlocked(&mut c, &state)?;

    server.take_write()?;
    let updated = match c.call(&Request::StudioApplyVoicePreset {
        channel: channel.to_owned(),
        preset: preset.to_owned(),
        by: StudioCaller::Agent,
    })? {
        Response::StudioMixerState { state } => state,
        other => return Err(unexpected(&other)),
    };

    let note =
        format!("Applied voice preset {preset:?} to {channel} as one undoable assistant step.");
    let mut obj = match mixer_state_json(&updated, &note) {
        J::Object(m) => m,
        _ => unreachable!(),
    };
    obj.insert("channel".into(), json!(channel));
    obj.insert("applied_preset".into(), json!(preset));
    Ok(ok_json(&J::Object(obj)))
}

/// A saved (not built-in) preset holds any values, so applying one is held to the same step
/// limit as `mixer_set` (D6, D17.18, F12). Values of a block the preset leaves off do not sound
/// and are not checked. The service checks this too.
fn check_saved_preset_steps(
    ch: &MixerChannelState,
    preset: &VoicePresetSummary,
) -> Result<(), String> {
    let block_off = |id: &str| {
        let block = id.split_once('.').map_or(id, |(b, _)| b);
        let switch = format!("{block}.enabled");
        preset
            .params
            .iter()
            .any(|p| p.id == switch && p.value < 0.5)
    };
    for want in &preset.params {
        if block_off(&want.id) {
            continue;
        }
        let Some(param) = ch.params.iter().find(|p| p.id == want.id) else {
            continue;
        };
        let Some(limit) = limits::mixer_max_step(param) else {
            continue;
        };
        let to = want.value.clamp(param.min, param.max);
        if (to - param.value).abs() > limit + 1e-3 {
            return Err(format!(
                "Voice preset {:?} was not applied to {}: it moves {} ({}) from {} to {}, and an \
                 assistant may move it at most {} per call. Apply the saved preset in Norse \
                 Voice, or move the values in steps with mixer_set.",
                preset.name,
                ch.channel,
                param.label,
                param.id,
                clean_f32(param.value),
                clean_f32(to),
                clean_f32(limit)
            ));
        }
    }
    Ok(())
}

fn save_voice_preset(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let channel = opt_str_arg(args, "channel")?;
    let name = str_arg(args, "name")?;
    let raw_values = args.get("values").filter(|v| !v.is_null());

    if channel.is_none() && raw_values.is_none() {
        return Err(
            "Provide at least one of \"channel\" (to save a channel strip's settings) or \
             \"values\" (explicit parameter values) when saving a voice preset."
                .into(),
        );
    }

    let mut c = Conn::open(server)?;
    let existing = fetch_voice_presets(&mut c)?;
    limits::check_new_voice_preset_name(&existing, name)?;

    let state = fetch_mixer_state(&mut c)?;
    if let Some(ch_id) = channel {
        let _ = find_input_channel(&state, ch_id, "saving a voice preset")?;
    }

    let explicit_values = match raw_values {
        None => None,
        Some(J::Array(arr)) if arr.is_empty() => {
            return Err(
                "The argument \"values\" must contain at least 1 parameter value (or omit it to \
                 save from \"channel\")."
                    .into(),
            );
        }
        Some(J::Array(arr)) => {
            let template_params = channel
                .and_then(|id| state.channels.iter().find(|c| c.channel == id))
                .or_else(|| state.channels.first())
                .map(|c| c.params.as_slice());
            let mut parsed = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                let J::Object(obj) = item else {
                    return Err(format!(
                        "Item #{} in \"values\" must be a JSON object with \"param\" and \"value\".",
                        idx + 1
                    ));
                };
                parsed.push(parse_preset_param_value(obj, template_params)?);
            }
            Some(parsed)
        }
        Some(_) => {
            return Err("The argument \"values\" must be a list of parameter objects.".into());
        }
    };

    server.take_write()?;
    let saved = match c.call(&Request::StudioSaveVoicePreset {
        channel: channel.unwrap_or("").to_owned(),
        name: name.to_owned(),
        create_only: true,
        by: StudioCaller::Agent,
        values: explicit_values,
    }) {
        Ok(Response::StudioVoicePresetSaved { preset }) => preset,
        Ok(other) => return Err(unexpected(&other)),
        Err(msg) => return Err(wrap_voice_preset_save_error(msg)),
    };

    let mut out = match voice_preset_json(&saved) {
        J::Object(m) => m,
        _ => unreachable!(),
    };
    out.insert("channel".into(), json!(channel));
    let note = match channel {
        Some(ch_id) => format!(
            "Saved channel {ch_id} as new user voice preset {:?} (id {:?}).",
            saved.name, saved.id
        ),
        None => format!(
            "Saved explicit settings as new user voice preset {:?} (id {:?}).",
            saved.name, saved.id
        ),
    };
    out.insert("note".into(), json!(note));
    Ok(ok_json(&J::Object(out)))
}

fn mixer_ab(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let channel = str_arg(args, "channel")?;
    let raw_slot = str_arg(args, "slot")?;
    let slot = parse_mixer_slot(raw_slot)?;

    let mut c = Conn::open(server)?;
    let state = fetch_mixer_state(&mut c)?;
    let _ = find_input_channel(&state, channel, "switching A/B slots")?;
    ensure_recording_unlocked(&mut c, &state)?;

    server.take_write()?;
    let (resp_channel, resp_slot) = match c.call(&Request::StudioMixerSelectAb {
        channel: channel.to_owned(),
        slot,
        by: StudioCaller::Agent,
    })? {
        Response::StudioMixerAbChanged { channel, slot } => (channel, slot),
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&json!({
        "channel": resp_channel,
        "slot": resp_slot,
        "undoable": true,
        "note": format!(
            "Switched {resp_channel} to slot {} as one undoable assistant step.",
            match resp_slot {
                MixerSlot::A => "A",
                MixerSlot::B => "B",
            }
        ),
    })))
}

fn mixer_levels(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let channel = str_arg(args, "channel")?;
    let fader_db = opt_f32_range(args, "fader_db", -60.0, 12.0)?;
    let pan = opt_f32_range(args, "pan", -1.0, 1.0)?;
    let mute = opt_bool_arg(args, "mute")?;
    let solo = opt_bool_arg(args, "solo")?;
    if fader_db.is_none() && pan.is_none() && mute.is_none() && solo.is_none() {
        return Err("Nothing to change: give fader_db, pan, mute or solo.".into());
    }

    let mut c = Conn::open(server)?;
    let state = fetch_mixer_state(&mut c)?;
    if channel != "mix" {
        find_input_channel(&state, channel, "levels")?;
    }
    ensure_recording_unlocked(&mut c, &state)?;

    server.take_write()?;
    let now = match c.call(&Request::StudioMixerSetControl {
        channel: channel.to_owned(),
        fader_db,
        pan,
        mute,
        solo,
        by: StudioCaller::Agent,
    })? {
        Response::StudioMixerState { state } => state,
        other => return Err(unexpected(&other)),
    };
    let what = if channel == "mix" {
        json!({ "channel": "mix", "fader_db": clean_f32(now.mix_fader_db) })
    } else {
        let ch = find_input_channel(&now, channel, "levels")?;
        json!({
            "channel": ch.channel,
            "fader_db": clean_f32(ch.fader_db),
            "pan": clean_f32(ch.pan),
            "mute": ch.mute,
            "solo": ch.solo,
        })
    };
    Ok(ok_json(&what))
}

fn mixer_copy_ab(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let channel = str_arg(args, "channel")?;
    let from = parse_mixer_slot(str_arg(args, "from")?)?;
    let to = match from {
        MixerSlot::A => MixerSlot::B,
        MixerSlot::B => MixerSlot::A,
    };

    let mut c = Conn::open(server)?;
    let state = fetch_mixer_state(&mut c)?;
    let ch = find_input_channel(&state, channel, "copying A/B slots")?;
    if !ch.software_processing_allowed {
        return Err(format!(
            "A/B slot copy on {channel} was not performed: software channel-strip processing is \
             disabled on PodMic USB (D17.6)."
        ));
    }
    ensure_recording_unlocked(&mut c, &state)?;

    server.take_write()?;
    let updated = match c.call(&Request::StudioMixerCopyAb {
        channel: channel.to_owned(),
        from,
        by: StudioCaller::Agent,
    })? {
        Response::StudioMixerState { state } => state,
        other => return Err(unexpected(&other)),
    };

    let slot_name = |s: MixerSlot| match s {
        MixerSlot::A => "A",
        MixerSlot::B => "B",
    };
    let note = format!(
        "Copied {channel} slot {} into slot {} as one undoable assistant step.",
        slot_name(from),
        slot_name(to)
    );
    let mut out = match mixer_state_json(&updated, &note) {
        J::Object(m) => m,
        _ => unreachable!(),
    };
    out.insert("channel".into(), json!(channel));
    out.insert("from".into(), json!(from));
    out.insert("to".into(), json!(to));
    out.insert("undoable".into(), json!(true));
    Ok(ok_json(&J::Object(out)))
}

fn mixer_undo(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let state = fetch_mixer_state(&mut c)?;
    ensure_recording_unlocked(&mut c, &state)?;
    if !state.can_undo {
        return Err("Nothing to undo in the mixer.".into());
    }

    server.take_write()?;
    let updated = match c.call(&Request::StudioMixerUndo {
        by: Some(StudioCaller::Agent),
    })? {
        Response::StudioMixerState { state } => state,
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&mixer_state_json(
        &updated,
        "Undid the assistant's latest mixer change.",
    )))
}

// -------------------------------------------------------------------------------------------------
// IPC helpers & safety guards
// -------------------------------------------------------------------------------------------------

fn fetch_mixer_state(c: &mut Conn) -> Result<MixerState, String> {
    match c.call(&Request::StudioMixerGet)? {
        Response::StudioMixerState { state } => Ok(state),
        other => Err(unexpected(&other)),
    }
}

fn fetch_voice_presets(c: &mut Conn) -> Result<Vec<VoicePresetSummary>, String> {
    match c.call(&Request::StudioVoicePresets)? {
        Response::StudioVoicePresets { presets } => Ok(presets),
        other => Err(unexpected(&other)),
    }
}

fn ensure_recording_unlocked(c: &mut Conn, mixer: &MixerState) -> Result<(), String> {
    if mixer.allow_agent_during_recording {
        return Ok(());
    }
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
        return Err(
            "Nothing was changed: assistant mixer adjustments during active recording (or while \
             paused) are disabled by default (D17.29). Ask the person to enable \"Allow \
             assistant mixer adjustments during recording\" in Recording Studio, or stop \
             recording first."
                .into(),
        );
    }
    Ok(())
}

fn available_channels_text(state: &MixerState) -> String {
    let mut names: Vec<&str> = state.channels.iter().map(|c| c.channel.as_str()).collect();
    names.push("mix");
    names.join(", ")
}

fn find_input_channel<'a>(
    state: &'a MixerState,
    channel: &str,
    action: &str,
) -> Result<&'a MixerChannelState, String> {
    if channel == "mix" {
        return Err(format!(
            "Channel \"mix\" is the master mix bus and does not support {action}. Choose an \
             input channel from mixer_get instead."
        ));
    }
    state
        .channels
        .iter()
        .find(|c| c.channel == channel)
        .ok_or_else(|| {
            format!(
                "No mixer channel called {channel:?} was found. Available channels: {}.",
                available_channels_text(state)
            )
        })
}

fn find_mixer_param<'a>(
    state: &'a MixerState,
    channel: &str,
    block: Option<&str>,
    raw_param: &str,
) -> Result<(&'a MixerParam, bool), String> {
    let param_id = resolve_param_id(block, raw_param)?;

    if channel == "mix" {
        if let Some(p) = state.mix_params.iter().find(|p| p.id == param_id) {
            return Ok((p, true));
        }
        let known: Vec<&str> = state.mix_params.iter().map(|p| p.id.as_str()).collect();
        return Err(format!(
            "Channel \"mix\" has no parameter called {param_id:?}. Mix-bus parameters are: {}.",
            known.join(", ")
        ));
    }

    let Some(ch) = state.channels.iter().find(|c| c.channel == channel) else {
        return Err(format!(
            "No mixer channel called {channel:?} was found. Available channels: {}.",
            available_channels_text(state)
        ));
    };

    if let Some(p) = ch.params.iter().find(|p| p.id == param_id) {
        return Ok((p, ch.software_processing_allowed));
    }

    if state.mix_params.iter().any(|p| p.id == param_id) {
        return Err(format!(
            "Parameter {param_id:?} belongs to channel \"mix\", not input channel {channel:?}."
        ));
    }

    // Also allow matching by bare key if unambiguous when block was omitted.
    if block.is_none() && !raw_param.contains('.') {
        let matches: Vec<&MixerParam> = ch.params.iter().filter(|p| p.key == raw_param).collect();
        if matches.len() == 1 {
            return Ok((matches[0], ch.software_processing_allowed));
        }
        if matches.len() > 1 {
            let candidates: Vec<&str> = matches.iter().map(|p| p.id.as_str()).collect();
            return Err(format!(
                "Parameter {raw_param:?} matches multiple blocks on {channel}: {}. Pass \
                 \"block\" or the full \"<stage>.<key>\" id.",
                candidates.join(", ")
            ));
        }
    }

    let sample_ids: Vec<&str> = ch.params.iter().take(8).map(|p| p.id.as_str()).collect();
    Err(format!(
        "Channel {channel:?} has no parameter called {param_id:?}. Call mixer_get for the full \
         list (for example: {}).",
        sample_ids.join(", ")
    ))
}

fn validate_stage_target(
    state: &MixerState,
    channel: &str,
    stage: MixerStage,
) -> Result<(), String> {
    if channel == "mix" {
        if stage != MixerStage::MixLimiter {
            return Err(format!(
                "Block {:?} belongs to input channel strips, not \"mix\". Only \"mix-limiter\" \
                 can be toggled on \"mix\".",
                stage_name(stage)
            ));
        }
        return Ok(());
    }
    let ch = find_input_channel(state, channel, "toggling channel-strip blocks")?;
    if stage == MixerStage::MixLimiter {
        return Err(
            "\"mix-limiter\" belongs to channel \"mix\", not an input channel strip.".into(),
        );
    }
    if !ch.software_processing_allowed {
        return Err(format!(
            "Block {:?} on {channel} was not changed: software channel-strip processing is \
             disabled on PodMic USB (D17.6). Use set_setting for the device's hardware controls, \
             or channel \"mix\" for the mix limiter.",
            stage_name(stage)
        ));
    }
    Ok(())
}

fn wrap_voice_preset_save_error(msg: String) -> String {
    let lower = msg.to_ascii_lowercase();
    if (lower.contains("already exists")
        || lower.contains("built-in")
        || lower.contains("immutable")
        || lower.contains("overwrite"))
        && !msg.contains(limits::VOICE_PRESET_OVERWRITE_REFUSED)
    {
        format!(
            "{msg} {}. Choose a new name instead.",
            limits::VOICE_PRESET_OVERWRITE_REFUSED
        )
    } else {
        msg
    }
}

// -------------------------------------------------------------------------------------------------
// Name & value parsing helpers
// -------------------------------------------------------------------------------------------------

fn resolve_param_id(block: Option<&str>, raw_param: &str) -> Result<String, String> {
    let param = raw_param.trim();
    if let Some(raw_block) = block {
        let stage = parse_mixer_stage(raw_block)?;
        let prefix = stage_name(stage);
        if let Some((p_stage_raw, p_key)) = param.split_once('.') {
            let p_stage = parse_mixer_stage(p_stage_raw)?;
            if p_stage != stage {
                return Err(format!(
                    "Parameter {param:?} does not belong to block {raw_block:?} ({prefix})."
                ));
            }
            return Ok(format!("{prefix}.{p_key}"));
        }
        return Ok(format!("{prefix}.{param}"));
    }

    if let Some((p_stage_raw, p_key)) = param.split_once('.')
        && let Ok(stage) = parse_mixer_stage(p_stage_raw)
    {
        return Ok(format!("{}.{p_key}", stage_name(stage)));
    }
    Ok(param.to_owned())
}

fn stage_name(stage: MixerStage) -> &'static str {
    match stage {
        MixerStage::Trim => "trim",
        MixerStage::HighPass => "high-pass",
        MixerStage::PopGuard => "pop-guard",
        MixerStage::NoiseReduction => "noise-reduction",
        MixerStage::Gate => "gate",
        MixerStage::Compressor => "compressor",
        MixerStage::DeEsser => "de-esser",
        MixerStage::VoiceEq => "voice-eq",
        MixerStage::Body => "body",
        MixerStage::Shine => "shine",
        MixerStage::MixLimiter => "mix-limiter",
    }
}

fn parse_mixer_stage(raw: &str) -> Result<MixerStage, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "trim" => Ok(MixerStage::Trim),
        "high-pass" | "high_pass" | "highpass" | "hpf" => Ok(MixerStage::HighPass),
        "pop-guard" | "pop_guard" | "popguard" => Ok(MixerStage::PopGuard),
        "noise-reduction" | "noise_reduction" | "noisereduction" | "denoise" | "noise" => {
            Ok(MixerStage::NoiseReduction)
        }
        "gate" => Ok(MixerStage::Gate),
        "compressor" | "comp" => Ok(MixerStage::Compressor),
        "de-esser" | "de_esser" | "deesser" => Ok(MixerStage::DeEsser),
        "voice-eq" | "voice_eq" | "voiceeq" | "eq" => Ok(MixerStage::VoiceEq),
        "body" => Ok(MixerStage::Body),
        "shine" => Ok(MixerStage::Shine),
        "mix-limiter" | "mix_limiter" | "mixlimiter" | "limiter" => Ok(MixerStage::MixLimiter),
        _ => Err(format!(
            "Unknown mixer block {raw:?}. Valid blocks are: trim, high-pass, pop-guard, \
             noise-reduction (denoise), gate, compressor, de-esser, voice-eq, body, shine, \
             mix-limiter."
        )),
    }
}

fn parse_mixer_slot(raw: &str) -> Result<MixerSlot, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "a" => Ok(MixerSlot::A),
        "b" => Ok(MixerSlot::B),
        _ => Err(format!("Invalid A/B slot {raw:?}. Choose \"a\" or \"b\".")),
    }
}

fn param_field_arg(obj: &Map<String, J>) -> Result<&str, String> {
    if obj.get("param").is_some_and(|v| !v.is_null()) {
        str_arg(obj, "param")
    } else if obj.get("id").is_some_and(|v| !v.is_null()) {
        str_arg(obj, "id")
    } else {
        str_arg(obj, "param")
    }
}

fn parse_preset_param_value(
    obj: &Map<String, J>,
    template_params: Option<&[MixerParam]>,
) -> Result<MixerParamValue, String> {
    let block = match opt_str_arg(obj, "block")? {
        Some(b) => Some(b),
        None => opt_str_arg(obj, "stage")?,
    };
    let raw_param = param_field_arg(obj)?;
    let raw_value = obj.get("value").ok_or_else(|| missing("value"))?;
    let resolved_id = resolve_param_id(block, raw_param)?;

    if resolved_id.starts_with("mix-limiter.") {
        return Err(format!(
            "Mix limiter parameter {resolved_id:?} cannot be saved in a voice preset."
        ));
    }

    if let Some(params) = template_params {
        if let Some(meta) = params.iter().find(|p| p.id == resolved_id) {
            let value = limits::resolve_mixer_value(meta, raw_value)?;
            return Ok(MixerParamValue {
                id: meta.id.clone(),
                value,
            });
        }
        if block.is_none() && !raw_param.contains('.') {
            let matches: Vec<&MixerParam> = params.iter().filter(|p| p.key == raw_param).collect();
            if matches.len() == 1 {
                let meta = matches[0];
                let value = limits::resolve_mixer_value(meta, raw_value)?;
                return Ok(MixerParamValue {
                    id: meta.id.clone(),
                    value,
                });
            }
            if matches.len() > 1 {
                let candidates: Vec<&str> = matches.iter().map(|p| p.id.as_str()).collect();
                return Err(format!(
                    "Parameter {raw_param:?} matches multiple blocks: {}. Pass \"block\" or the \
                     full \"<stage>.<key>\" id.",
                    candidates.join(", ")
                ));
            }
        }
        return Err(format!(
            "Unknown voice preset parameter {resolved_id:?}. Call mixer_get to see channel-strip \
             parameter ids."
        ));
    }

    let value = match raw_value {
        J::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        J::Number(n) => n
            .as_f64()
            .filter(|v| v.is_finite())
            .map(|v| v as f32)
            .ok_or_else(|| format!("Value for {resolved_id:?} must be a finite number."))?,
        J::String(s) => {
            let trimmed = s.trim();
            match trimmed.to_ascii_lowercase().as_str() {
                "on" | "true" | "yes" => 1.0,
                "off" | "false" | "no" => 0.0,
                _ => trimmed
                    .split_whitespace()
                    .next()
                    .and_then(|tok| tok.parse::<f64>().ok())
                    .filter(|v| v.is_finite())
                    .map(|v| v as f32)
                    .ok_or_else(|| {
                        format!("Value for {resolved_id:?} must be a finite number or true/false.")
                    })?,
            }
        }
        _ => {
            return Err(format!(
                "Value for {resolved_id:?} must be a finite number or true/false."
            ));
        }
    };
    Ok(MixerParamValue {
        id: resolved_id,
        value,
    })
}

// -------------------------------------------------------------------------------------------------
// JSON serialization helpers
// -------------------------------------------------------------------------------------------------

fn clean_f32(v: f32) -> J {
    if v.is_finite() {
        json!((f64::from(v) * 10_000.0).round() / 10_000.0)
    } else {
        J::Null
    }
}

fn mixer_param_json(p: &MixerParam) -> J {
    let max_step = limits::mixer_max_step(p).map(clean_f32).unwrap_or(J::Null);
    json!({
        "id": p.id,
        "stage": p.stage,
        "key": p.key,
        "label": p.label,
        "unit": p.unit,
        "min": clean_f32(p.min),
        "max": clean_f32(p.max),
        "step": clean_f32(p.step),
        "default": clean_f32(p.default),
        "scale": p.scale,
        "stepped": p.stepped,
        "simple": p.simple,
        "value": clean_f32(p.value),
        "writable": p.writable,
        "max_step_per_call": max_step,
    })
}

fn mixer_channel_json(ch: &MixerChannelState) -> J {
    let params: Vec<J> = ch.params.iter().map(mixer_param_json).collect();
    json!({
        "channel": ch.channel,
        "label": ch.label,
        "slot": ch.slot,
        "preset": ch.preset,
        "preset_edited": ch.preset_edited,
        "fader_db": clean_f32(ch.fader_db),
        "pan": clean_f32(ch.pan),
        "mute": ch.mute,
        "solo": ch.solo,
        "software_processing_allowed": ch.software_processing_allowed,
        "latency_ms": clean_f32(ch.latency_ms),
        "one_voice": ch.one_voice,
        "params": params,
    })
}

fn mixer_state_json(state: &MixerState, note: &str) -> J {
    let channels: Vec<J> = state.channels.iter().map(mixer_channel_json).collect();
    let mix_params: Vec<J> = state.mix_params.iter().map(mixer_param_json).collect();
    json!({
        "channels": channels,
        "mix_params": mix_params,
        "mix_fader_db": clean_f32(state.mix_fader_db),
        "allow_agent_during_recording": state.allow_agent_during_recording,
        "can_undo": state.can_undo,
        "can_redo": state.can_redo,
        "note": note,
    })
}

fn build_mixer_note(state: &MixerState) -> String {
    let has_locked_podmic = state
        .channels
        .iter()
        .any(|c| !c.software_processing_allowed);
    let mut parts = Vec::new();
    if state.allow_agent_during_recording {
        parts.push("Assistant mixer changes during recording are allowed.");
    } else {
        parts.push(
            "Assistant mixer changes during active recording are disabled by default (D17.29).",
        );
    }
    if has_locked_podmic {
        parts.push("Channels with software_processing_allowed = false (PodMic USB per D17.6) must be adjusted via hardware settings (set_setting), while channel \"mix\" remains writable.");
    }
    parts.join(" ")
}

/// The service sends `lufs_i` on the mix entry only when the engine measured the recorded mix
/// (F6); the estimate never has it.
fn mix_is_measured(m: &MixerChannelMeters) -> bool {
    m.lufs_i.is_some()
}

fn mixer_meters_json(m: &MixerChannelMeters) -> J {
    let mut out = json!({
        "channel": m.channel,
        "estimated": m.channel == "mix" && !mix_is_measured(m),
        "peak_db": clean_f32(m.peak_db),
        "rms_db": clean_f32(m.rms_db),
        "lufs_m": m.lufs_m.map(clean_f32).unwrap_or(J::Null),
        "lufs_s": m.lufs_s.map(clean_f32).unwrap_or(J::Null),
        "lufs_i": m.lufs_i.map(clean_f32).unwrap_or(J::Null),
        "noise_floor_db": m.noise_floor_db.map(clean_f32).unwrap_or(J::Null),
        "voice_activity_pct": m.voice_activity_pct.map(clean_f32).unwrap_or(J::Null),
        "reduction": {
            "pop_guard_db": clean_f32(m.reduction.pop_guard_db),
            "gate_db": clean_f32(m.reduction.gate_db),
            "compressor_db": clean_f32(m.reduction.compressor_db),
            "de_esser_db": clean_f32(m.reduction.de_esser_db),
        },
    });
    if m.channel == "mix" {
        out["reduction"]["mix_limiter_db"] = clean_f32(m.reduction.mix_limiter_db);
    }
    out
}

fn voice_preset_json(p: &VoicePresetSummary) -> J {
    let values: Vec<J> = p
        .params
        .iter()
        .map(|pv| json!({ "id": pv.id, "value": clean_f32(pv.value) }))
        .collect();
    json!({
        "id": p.id,
        "name": p.name,
        "description": p.style,
        "built_in": p.builtin,
        "loudness_target": p.target,
        "values": values,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mix_entry_is_estimated_only_without_the_engines_integrated_loudness() {
        let mut m = MixerChannelMeters {
            channel: "mix".into(),
            peak_db: -3.0,
            rms_db: -20.0,
            lufs_m: Some(-19.0),
            lufs_s: Some(-19.5),
            lufs_i: None,
            noise_floor_db: None,
            voice_activity_pct: None,
            reduction: nv_ipc::MixerGainReduction::default(),
        };
        let j = mixer_meters_json(&m);
        assert_eq!(j["estimated"], true);
        assert_eq!(j["lufs_i"], J::Null);
        m.lufs_i = Some(-20.0);
        m.reduction.mix_limiter_db = -1.5;
        let j = mixer_meters_json(&m);
        assert_eq!(j["estimated"], false);
        assert_eq!(j["reduction"]["mix_limiter_db"], -1.5);
        // A channel strip is never an estimate, with or without lufs_i.
        m.channel = "pw:mic".into();
        m.lufs_i = None;
        assert_eq!(mixer_meters_json(&m)["estimated"], false);
    }

    #[test]
    fn parses_mixer_blocks_and_aliases() {
        assert_eq!(
            parse_mixer_stage("high-pass").unwrap(),
            MixerStage::HighPass
        );
        assert_eq!(parse_mixer_stage("highpass").unwrap(), MixerStage::HighPass);
        assert_eq!(
            parse_mixer_stage("denoise").unwrap(),
            MixerStage::NoiseReduction
        );
        assert_eq!(
            parse_mixer_stage("noise-reduction").unwrap(),
            MixerStage::NoiseReduction
        );
        assert_eq!(
            parse_mixer_stage("pop-guard").unwrap(),
            MixerStage::PopGuard
        );
        assert_eq!(parse_mixer_stage("de-esser").unwrap(), MixerStage::DeEsser);
        assert_eq!(parse_mixer_stage("voice-eq").unwrap(), MixerStage::VoiceEq);
        assert_eq!(parse_mixer_stage("body").unwrap(), MixerStage::Body);
        assert_eq!(parse_mixer_stage("shine").unwrap(), MixerStage::Shine);
        assert_eq!(parse_mixer_stage("gate").unwrap(), MixerStage::Gate);
        assert_eq!(
            parse_mixer_stage("compressor").unwrap(),
            MixerStage::Compressor
        );
        assert_eq!(
            parse_mixer_stage("mix-limiter").unwrap(),
            MixerStage::MixLimiter
        );
        assert!(parse_mixer_stage("reverb").is_err());
    }

    #[test]
    fn resolves_param_ids_with_and_without_block() {
        assert_eq!(
            resolve_param_id(Some("voice-eq"), "presence").unwrap(),
            "voice-eq.presence"
        );
        assert_eq!(
            resolve_param_id(Some("denoise"), "amount").unwrap(),
            "noise-reduction.amount"
        );
        assert_eq!(
            resolve_param_id(Some("voice-eq"), "voice-eq.presence").unwrap(),
            "voice-eq.presence"
        );
        assert_eq!(
            resolve_param_id(None, "denoise.amount").unwrap(),
            "noise-reduction.amount"
        );
        assert_eq!(resolve_param_id(None, "trim.gain").unwrap(), "trim.gain");
        assert!(resolve_param_id(Some("gate"), "voice-eq.presence").is_err());
    }

    #[test]
    fn parses_ab_slots() {
        assert_eq!(parse_mixer_slot("a").unwrap(), MixerSlot::A);
        assert_eq!(parse_mixer_slot("B").unwrap(), MixerSlot::B);
        assert!(parse_mixer_slot("c").is_err());
    }
}
