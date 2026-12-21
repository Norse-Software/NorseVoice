//! Voice effect MCP tools (D17.56, VX6): read the effects, choose and switch them on, switch
//! them off, and save a custom effect.
//!
//! The service marks every MCP client as the assistant itself, so it is the service that refuses
//! the things the assistant may not do: switching on or changing an effect while a recording runs
//! or, with "Norse Voice Mix" on, without "Allow the assistant to change voice effects live";
//! switching on after the safety fuse tripped; deleting a saved effect; changing the voice effect
//! settings; resetting the fuse; replacing a saved effect. This module adds the same small-step
//! and rate limits as the mixer tools, and turns the service's refusals into messages that say
//! what the person can do. There is deliberately no tool that changes the permission, deletes an
//! effect or resets the fuse.

use crate::NorseVoiceMcp;
use crate::limits::{MAX_DB_STEP, MAX_FRACTION_STEP};
use crate::script::opt_bool_arg;
use crate::studio::{opt_f32_range, opt_str_arg};
use crate::tools::{Args, Conn, ok_json, read_only, str_arg, tool, unexpected, write};
use nv_ipc::{
    Request, Response, StudioCaller, VoiceFxChannel, VoiceFxEffectInfo, VoiceFxOnFault,
    VoiceFxParamInfo, VoiceFxStatus,
};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Value as J, json};
use std::collections::BTreeMap;

/// The slack allowed when comparing a step with its limit (values travel as `f32`).
const SLACK: f32 = 1e-3;

/// What every effect costs while it is on.
const LATENCY_NOTE: &str = "While an effect is on it adds a fixed 25 ms to the processed track, \
                            the mix and \"Norse Voice Mix\" (the raw track is not delayed).";

pub(crate) fn tool_list() -> Vec<Tool> {
    let channel = json!({
        "type": "string",
        "description": "Mixer channel id from voice_fx_get or mixer_get (a device id, or for a \
                        wireless receiver \"<device>/tx1\" or \"<device>/tx2\"). Leave it out \
                        for every channel."
    });
    vec![
        tool(
            "voice_fx_get",
            "Read the voice effect of each mixer channel: whether it is on, the chosen effect \
             and name, the amount (0-100, 50 is the effect's own setting) and what the slider is \
             called, every value in physical units, the delay it adds, and any fault. Also says \
             whether effects may be switched on at all (the safety fuse), \"If a voice effect \
             fails\", and whether the person has switched on \"Allow the assistant to change \
             voice effects live\". Choosing an effect does NOT switch it on; \"on\" tells. \
             Starts nothing.",
            json!({
                "type": "object",
                "properties": { "channel": channel }
            }),
            read_only(),
        ),
        tool(
            "voice_fx_list",
            "List the voice effects to choose from (ready-made ones and the person's saved \
             ones: id, name, one-line description, the slider's name, whether it changes pitch, \
             and its values at amount 50) and every parameter with id, key, group, unit, \
             min, max, step and default. Read it before voice_fx_set. Disguise-type effects make \
             a voice harder to recognise, but they are not a privacy tool: a person can still \
             be recognised by what they say and how, and the raw track is never changed.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "voice_fx_set",
            "Choose a voice effect, set its amount or values, and/or switch it on or off on one \
             channel (or on every channel when \"channel\" is left out). Choosing an effect does \
             NOT switch it on: give on=true for that. Fields left out stay as they are. \
             \"effect\" is a ready-made id, a saved effect's id (voice_fx_list), \"custom\" or \
             \"off\". \"amount\" is 0-100. \"params\" sets single values by id or key (for \
             example {\"pitch\": -3}); it makes the effect \"custom\". While on, an effect \
             adds a fixed 25 ms to the processed track, the mix and \"Norse Voice Mix\", and \
             it does not change the raw track or the soundboard. Limits for AI assistants: \
             REFUSED while a recording runs; REFUSED while \"Norse Voice Mix\" is on unless the \
             person switched on \"Allow the assistant to change voice effects live\" in \
             Settings (it cannot be changed from here); refused after the safety fuse tripped \
             (the person presses \"Try again\"). Changing the amount or a value of an effect \
             that is chosen already moves at most 10 % of its range per call (6 dB for dB \
             values); choosing an effect has no such step. At most 5 changes per second. One \
             undoable step labeled \"Assistant\" (mixer_undo, which has the same limits). To \
             switch off use voice_fx_off, which is never refused. The answer gives the state \
             now and the step id.",
            json!({
                "type": "object",
                "properties": {
                    "channel": channel,
                    "effect": {
                        "type": "string",
                        "description": "Effect id from voice_fx_list, \"custom\" (keep the current values as the person's own) or \"off\"."
                    },
                    "amount": {
                        "type": "number",
                        "minimum": 0,
                        "maximum": 100,
                        "description": "The Simple view's slider, 0-100. Ignored by \"custom\"."
                    },
                    "params": {
                        "type": "object",
                        "description": "Values by parameter id or key from voice_fx_list, in the parameter's unit, for example {\"pitch\": -3}.",
                        "additionalProperties": { "type": "number" }
                    },
                    "on": {
                        "type": "boolean",
                        "description": "true switches the effect on, false off. Leave it out to keep it as it is: choosing an effect alone does not switch it on."
                    }
                }
            }),
            write(),
        ),
        tool(
            "voice_fx_off",
            "Switch the voice effect off on one channel, or on every channel when \"channel\" is \
             left out. ALWAYS allowed: also while a recording runs, while \"Norse Voice Mix\" is \
             on, and after a fault; it does not count toward the rate limit. The chosen effect \
             and its values are kept, so the person can switch it on again. Undoable with \
             mixer_undo (the person can undo it too).",
            json!({
                "type": "object",
                "properties": { "channel": channel }
            }),
            write(),
        ),
        tool(
            "voice_fx_save_preset",
            "Save a custom voice effect under a NEW id, as a file on this computer. The values \
             come from \"params\" and/or from the effect of \"channel\" now (with params \
             changing its values). An id that is saved already is refused: replacing it needs \
             the person's confirmation in Norse Voice. Ready-made ids cannot be used. Deleting \
             saved effects is done by the person. Counts as one change toward the limit of 5 \
             per second.",
            json!({
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "1-64 lower-case letters, digits and \"-\", for example \"my-robot\"."
                    },
                    "name": {
                        "type": "string",
                        "description": "What the menu shows, 1-64 characters."
                    },
                    "channel": {
                        "type": "string",
                        "description": "Take the values from this channel's effect."
                    },
                    "params": {
                        "type": "object",
                        "description": "Values by parameter id or key. Give these, a channel, or both.",
                        "additionalProperties": { "type": "number" }
                    }
                },
                "required": ["id", "name"]
            }),
            write(),
        ),
    ]
}

/// Dispatches a voice effect tool call, returning `None` if `name` belongs elsewhere.
pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    args: &Args,
) -> Option<Result<CallToolResult, String>> {
    match name {
        "voice_fx_get" => Some(voice_fx_get(server, args)),
        "voice_fx_list" => Some(voice_fx_list(server)),
        "voice_fx_set" => Some(voice_fx_set(server, args)),
        "voice_fx_off" => Some(voice_fx_off(server, args)),
        "voice_fx_save_preset" => Some(voice_fx_save_preset(server, args)),
        _ => None,
    }
}

// -------------------------------------------------------------------------------------------------
// Answers
// -------------------------------------------------------------------------------------------------

fn clean(v: f32) -> J {
    if v.is_finite() {
        json!((f64::from(v) * 1_000.0).round() / 1_000.0)
    } else {
        J::Null
    }
}

fn channel_json(c: &VoiceFxChannel) -> J {
    let params: BTreeMap<&String, J> = c.params.iter().map(|(k, v)| (k, clean(*v))).collect();
    let note = if let Some(f) = &c.fault {
        f.message.clone()
    } else if c.on {
        format!(
            "The effect is on and adds {} ms. {}",
            clean(c.latency_ms),
            if c.podmic {
                "This is a PodMic USB: the rest of the strip stays off, and the microphone's own \
                 monitoring plays the normal voice."
            } else {
                ""
            }
        )
        .trim_end()
        .to_owned()
    } else if c.effect.is_some() {
        "An effect is chosen but switched off. voice_fx_set with on=true switches it on.".to_owned()
    } else {
        "No effect is chosen. Choose one with voice_fx_set (see voice_fx_list) and on=true."
            .to_owned()
    };
    json!({
        "channel": c.channel,
        "label": c.label,
        "on": c.on,
        "effect": c.effect,
        "custom": c.custom,
        "name": c.name,
        "amount": clean(c.amount),
        "amount_label": c.amount_label,
        "params": params,
        "running": c.running,
        "latency_ms": clean(c.latency_ms),
        "monitor_latency_ms": clean(c.monitor_latency_ms),
        "fault": c.fault.as_ref().map(|f| json!({
            "reason": f.reason, "muted": f.muted, "message": f.message,
        })),
        "podmic": c.podmic,
        "note": note,
    })
}

fn status_json(status: &VoiceFxStatus, step_id: Option<u64>, include_step: bool, note: &str) -> J {
    let mut o = json!({
        "channels": status.channels.iter().map(channel_json).collect::<Vec<_>>(),
        "available": status.available,
        "unavailable_because": status.reason,
        "on_fault": match status.on_fault {
            VoiceFxOnFault::Mute => "mute",
            VoiceFxOnFault::PlainVoice => "plain-voice",
        },
        "allow_assistant_live": status.allow_assistant_live,
        "note": note,
    });
    if include_step {
        o["step_id"] = json!(step_id);
        o["undoable"] = json!(step_id.is_some());
    }
    o
}

fn limits_note(status: &VoiceFxStatus) -> String {
    let mut s = format!("{LATENCY_NOTE} ");
    if !status.available {
        s.push_str(
            "Effects cannot be switched on now: the safety fuse tripped after repeated failures; \
             the person presses \"Try again\" in Norse Voice. voice_fx_off still works. ",
        );
    }
    s.push_str(
        "The assistant cannot switch on or change an effect while a recording runs; voice_fx_off \
         always works. ",
    );
    if status.allow_assistant_live {
        s.push_str(
            "The person allowed live changes, so effects may be changed while Norse Voice Mix \
             is on.",
        );
    } else {
        s.push_str(
            "While Norse Voice Mix is on, switching on or changing needs the person to switch \
             on \"Allow the assistant to change voice effects live\" (Settings).",
        );
    }
    s
}

fn effect_json(e: &VoiceFxEffectInfo) -> J {
    let params: BTreeMap<&String, J> = e.params.iter().map(|(k, v)| (k, clean(*v))).collect();
    json!({
        "id": e.id,
        "name": e.name,
        "description": e.description,
        "builtin": e.builtin,
        "amount_label": e.amount_label,
        "uses_pitch": e.uses_pitch,
        "params": params,
    })
}

fn param_json(p: &VoiceFxParamInfo) -> J {
    json!({
        "id": p.id, "key": p.key, "label": p.label, "group": p.group, "unit": p.unit,
        "min": clean(p.min), "max": clean(p.max), "step": clean(p.step),
        "default": clean(p.default),
    })
}

// -------------------------------------------------------------------------------------------------
// Service calls
// -------------------------------------------------------------------------------------------------

/// A refusal of the service, with what the person can do added to it.
fn explain(message: String) -> String {
    let lower = message.to_lowercase();
    let help = if lower.contains("while a recording runs") {
        " The person can stop the recording and then ask again, or switch the effect off \
         themselves in Norse Voice. voice_fx_off works during a recording."
    } else if lower.contains("change voice effects live") {
        " The person can switch on \"Allow the assistant to change voice effects live\" in \
         Settings, or turn off \"Make the mix available to other programs\" (see get_voice_mix). \
         The assistant cannot change that setting. voice_fx_off works either way."
    } else if lower.contains("voice effects are switched off") {
        " The person can press \"Try again\" in Norse Voice once the cause is fixed. The \
         assistant cannot reset the safety fuse. voice_fx_off still works."
    } else if lower.contains("saved already") {
        " Choose another id, or ask the person to replace it in Norse Voice."
    } else {
        ""
    };
    format!("{message}{help} Nothing was changed.")
}

fn fetch_status(c: &mut Conn, channel: Option<&str>) -> Result<VoiceFxStatus, String> {
    match c.call(&Request::VoiceFxStatus {
        channel: channel.map(str::to_owned),
    })? {
        Response::VoiceFx { status, .. } => Ok(status),
        other => Err(unexpected(&other)),
    }
}

fn fetch_list(c: &mut Conn) -> Result<(Vec<VoiceFxEffectInfo>, Vec<VoiceFxParamInfo>), String> {
    match c.call(&Request::VoiceFxList)? {
        Response::VoiceFxEffects { effects, params } => Ok((effects, params)),
        other => Err(unexpected(&other)),
    }
}

fn voice_fx_get(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let channel = opt_str_arg(args, "channel")?;
    let mut c = Conn::open(server)?;
    let status = fetch_status(&mut c, channel)?;
    let note = limits_note(&status);
    Ok(ok_json(&status_json(&status, None, false, &note)))
}

fn voice_fx_list(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let (effects, params) = fetch_list(&mut c)?;
    Ok(ok_json(&json!({
        "effects": effects.iter().map(effect_json).collect::<Vec<_>>(),
        "params": params.iter().map(param_json).collect::<Vec<_>>(),
        "note": format!(
            "Choose one with voice_fx_set (effect, then on=true to switch it on). {LATENCY_NOTE} \
             Disguise-type effects make a voice harder to recognise but are not a privacy tool."
        ),
    })))
}

/// The `params` argument: values by id or key.
fn params_arg(args: &Args, name: &str) -> Result<BTreeMap<String, f32>, String> {
    let mut out = BTreeMap::new();
    match args.get(name) {
        None | Some(J::Null) => {}
        Some(J::Object(m)) => {
            for (k, v) in m {
                let n = v
                    .as_f64()
                    .filter(|x| x.is_finite())
                    .ok_or_else(|| format!("The value of {k:?} in {name:?} must be a number."))?;
                out.insert(k.clone(), n as f32);
            }
        }
        Some(_) => {
            return Err(format!(
                "The argument {name:?} must be an object of numbers by parameter id or key."
            ));
        }
    }
    Ok(out)
}

/// The same test the service uses for "only switches off".
fn is_only_off(effect: Option<&str>, amount: Option<f32>, params: bool, on: Option<bool>) -> bool {
    amount.is_none()
        && !params
        && matches!(
            (effect, on),
            (None, Some(false)) | (Some("off"), None | Some(false))
        )
}

/// The largest change of one value in one call.
fn step_limit(unit: &str, min: f32, max: f32) -> f32 {
    if unit == "dB" {
        MAX_DB_STEP
    } else {
        (max - min) * MAX_FRACTION_STEP
    }
}

fn check_steps(
    status: &VoiceFxStatus,
    infos: &[VoiceFxParamInfo],
    amount: Option<f32>,
    params: &BTreeMap<String, f32>,
) -> Result<(), String> {
    for ch in &status.channels {
        if ch.effect.is_none() {
            continue;
        }
        if let Some(a) = amount {
            let max = limits_step_amount();
            if (a - ch.amount).abs() > max + SLACK {
                let toward = ch.amount + (a - ch.amount).signum() * max;
                return Err(format!(
                    "Nothing was changed: the amount on {} is {} and may move at most {} per call \
                     (10 % of 0-100), so {} is too far. Try {} first.",
                    ch.channel,
                    clean(ch.amount),
                    clean(max),
                    clean(a),
                    clean(toward)
                ));
            }
        }
        for (k, v) in params {
            let Some(info) = infos.iter().find(|i| &i.id == k || &i.key == k) else {
                continue; // the service names the unknown parameter
            };
            let Some(now) = ch.params.get(&info.id) else {
                continue;
            };
            let max = step_limit(&info.unit, info.min, info.max);
            if (v - now).abs() > max + SLACK {
                let toward = now + (v - now).signum() * max;
                return Err(format!(
                    "Nothing was changed: {} on {} is {} {} and may move at most {} {} per call, \
                     so {} is too far. Try {} first.",
                    info.key,
                    ch.channel,
                    clean(*now),
                    info.unit,
                    clean(max),
                    info.unit,
                    clean(*v),
                    clean(toward)
                ));
            }
        }
    }
    Ok(())
}

fn limits_step_amount() -> f32 {
    100.0 * MAX_FRACTION_STEP
}

fn voice_fx_set(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let channel = opt_str_arg(args, "channel")?;
    let effect = opt_str_arg(args, "effect")?;
    let amount = opt_f32_range(args, "amount", 0.0, 100.0)?;
    let params = params_arg(args, "params")?;
    let on = opt_bool_arg(args, "on")?;
    if effect.is_none() && amount.is_none() && params.is_empty() && on.is_none() {
        return Err(
            "Nothing was changed: give at least one of effect, amount, params or on. Choosing an \
             effect does not switch it on; give on=true for that."
                .into(),
        );
    }
    if effect == Some("off") && on == Some(true) {
        return Err("Nothing was changed: choose an effect to switch on, not \"off\".".into());
    }
    let only_off = is_only_off(effect, amount, !params.is_empty(), on);

    let mut c = Conn::open(server)?;
    // Small steps only for an effect that is chosen already and keeps being the same one.
    if !only_off && effect.is_none_or(|e| e == "custom") && (amount.is_some() || !params.is_empty())
    {
        let status = fetch_status(&mut c, channel)?;
        let (_, infos) = fetch_list(&mut c)?;
        check_steps(&status, &infos, amount, &params)?;
    }
    if !only_off {
        server.take_write()?;
    }
    let (status, step_id) = match c
        .call(&Request::VoiceFxSet {
            channel: channel.map(str::to_owned),
            effect: effect.map(str::to_owned),
            amount,
            params,
            on,
            by: StudioCaller::Agent,
        })
        .map_err(explain)?
    {
        Response::VoiceFx { status, step_id } => (status, step_id),
        other => return Err(unexpected(&other)),
    };
    let note = match step_id {
        Some(id) => format!(
            "Changed (step {id}; mixer_undo takes it back). {}",
            limits_note(&status)
        ),
        None => format!(
            "Nothing changed: it was set like that already. {}",
            limits_note(&status)
        ),
    };
    Ok(ok_json(&status_json(&status, step_id, true, &note)))
}

fn voice_fx_off(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let channel = opt_str_arg(args, "channel")?;
    let mut c = Conn::open(server)?;
    // Never refused and never rate limited: switching off must always work.
    let (status, step_id) = match c
        .call(&Request::VoiceFxSet {
            channel: channel.map(str::to_owned),
            effect: None,
            amount: None,
            params: BTreeMap::new(),
            on: Some(false),
            by: StudioCaller::Agent,
        })
        .map_err(explain)?
    {
        Response::VoiceFx { status, step_id } => (status, step_id),
        other => return Err(unexpected(&other)),
    };
    let note = match step_id {
        Some(id) => format!(
            "Switched off (step {id}; mixer_undo takes it back). The chosen effect is kept."
        ),
        None => "The voice effect was off already.".to_owned(),
    };
    Ok(ok_json(&status_json(&status, step_id, true, &note)))
}

fn voice_fx_save_preset(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let id = str_arg(args, "id")?;
    let name = str_arg(args, "name")?;
    let channel = opt_str_arg(args, "channel")?;
    let params = params_arg(args, "params")?;
    if channel.is_none() && params.is_empty() {
        return Err("Nothing was saved: give params, or a channel to take the values from.".into());
    }
    let mut c = Conn::open(server)?;
    server.take_write()?;
    let effects = match c
        .call(&Request::VoiceFxSave {
            id: id.to_owned(),
            name: name.to_owned(),
            channel: channel.map(str::to_owned),
            params,
            overwrite: false,
            by: StudioCaller::Agent,
        })
        .map_err(explain)?
    {
        Response::VoiceFxEffects { effects, .. } => effects,
        other => return Err(unexpected(&other)),
    };
    let saved = effects.iter().find(|e| e.id == id);
    Ok(ok_json(&json!({
        "saved": saved.map(effect_json),
        "note": format!(
            "Saved as {id:?}. Choose it with voice_fx_set (effect = {id:?}, on = true). Replacing \
             or deleting it is done by the person in Norse Voice."
        ),
    })))
}
