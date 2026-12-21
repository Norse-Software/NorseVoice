//! The tools: their descriptions for the assistant, and what each one does.

use crate::NorseVoiceMcp;
use crate::limits::{self, fmt_num, unit_of, verification_name, with_unit};
use crate::{
    chapters, cleanup, edits, export_tools, hits, mixer, script, soundboard, studio, voice_fx,
};
use crate::{processing, update, voice_fx_apply};
use nv_core::{ParamKind, Value};
use nv_ipc::{Client, DeviceSummary, ParamState, ProfileSummary, Request, Response};
use rmcp::model::{CallToolResult, ContentBlock, Tool, ToolAnnotations};
use serde_json::{Map, Value as J, json};

pub(crate) type Args = Map<String, J>;

/// True for the tools of voice effects, hidden while the service has them switched off (D17.58).
pub(crate) fn is_voice_fx(name: &str) -> bool {
    name.starts_with("voice_fx_")
}

/// The tools this server offers while the service has `experimental` switched on.
pub fn tool_list_for(experimental: nv_ipc::Experimental) -> Vec<Tool> {
    let mut tools = tool_list();
    if !experimental.voice_fx {
        tools.retain(|t| !is_voice_fx(&t.name));
        for t in &mut tools {
            if t.name == "choose_version" {
                *t = processing::choose_version_tool(false);
            }
        }
    }
    tools
}

/// Every tool this server has, those of voice effects included (see [`tool_list_for`]).
pub fn tool_list() -> Vec<Tool> {
    let device = json!({
        "type": "string",
        "description": "Device id from list_devices, for example \"sim-podmic-usb\"."
    });
    let mut tools = vec![
        tool(
            "list_devices",
            "List the microphones Norse Voice knows: id, name, model, whether it is simulated, \
             whether it can be controlled (and if not, why and what the person can do), the \
             capabilities allowed now, and the profile applied last. Call this first; the other \
             tools take a device id from here.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "get_device_state",
            "Show every setting of one device: id, label, capability, kind (toggle, number with \
             min/max/step/unit, or choice with its names), current value, whether it may be \
             changed now (writable), its verification status, and the largest change allowed per \
             call. Read this before changing anything.",
            json!({
                "type": "object",
                "properties": { "device": device },
                "required": ["device"]
            }),
            read_only(),
        ),
        tool(
            "set_setting",
            "Change one setting on a device. Use the setting id from get_device_state. The value \
             is true/false for a toggle, a number for a number setting, and a choice name (for \
             example \"Split\") or its index for a choice. Limits for AI assistants: only settings \
             marked writable; a number moves at most 6 dB per call (10 % of its range for other \
             units), so larger changes take several calls; at most 5 changes per second; refused while a recording is \
             running (the person changes settings then). On a real device a quick series of \
             changes of one setting is collected, so the answer can take a fraction of a second. \
             The answer gives the value the device reports back.",
            json!({
                "type": "object",
                "properties": {
                    "device": device,
                    "param": {
                        "type": "string",
                        "description": "Setting id from get_device_state, for example \"input.gain\"."
                    },
                    "value": {
                        "type": ["boolean", "number", "string"],
                        "description": "New value: true/false, a number, or a choice name."
                    }
                },
                "required": ["device", "param", "value"]
            }),
            write(),
        ),
        tool(
            "mute",
            "Mute or unmute a microphone (on = true mutes it). Only devices with a mute control; \
             counts as one change towards the limit of 5 per second. Refused while a recording is running.",
            json!({
                "type": "object",
                "properties": {
                    "device": device,
                    "on": { "type": "boolean", "description": "true to mute, false to unmute." }
                },
                "required": ["device", "on"]
            }),
            write(),
        ),
        tool(
            "get_kept_settings",
            "For a microphone that forgets its settings when unplugged (the NT-USB+), Norse Voice \
             keeps the person's settings on this computer and puts them back when it connects, \
             when the service starts and after the computer wakes up. This shows what happened \
             last time: adopted (nothing kept yet, nothing written), applied, failed, or \
             conflict (the microphone was changed in RØDE Central or on another computer, so \
             nothing was written). In a conflict it lists each setting with the person's value \
             and the microphone's, and the two choices. Only the person chooses, in the Norse \
             Voice window or with norse-voice-ctl; the assistant cannot.",
            json!({
                "type": "object",
                "properties": { "device": device },
                "required": ["device"]
            }),
            read_only(),
        ),
        tool(
            "list_profiles",
            "List the saved profiles (name, the device model each is for, and whether it is the \
             model's default). Profiles are files on this computer, never stored on the \
             microphone. Deleting profiles and choosing the default is done by the person in \
             Norse Voice.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "apply_profile",
            "Apply a saved profile to a device. Settings the device or Norse Voice refuses are \
             skipped and listed with the reason, and the person sees the profile as edited. The profile \
             must be made for the device's model. Refused while a recording is running.",
            json!({
                "type": "object",
                "properties": {
                    "device": device,
                    "name": { "type": "string", "description": "Profile name from list_profiles." }
                },
                "required": ["device", "name"]
            }),
            write(),
        ),
        tool(
            "save_profile",
            "Save the device's current settings as a NEW profile on this computer. A name that \
             already exists is refused: overwriting a profile needs the person to confirm it in \
             Norse Voice.",
            json!({
                "type": "object",
                "properties": {
                    "device": device,
                    "name": {
                        "type": "string",
                        "description": "A new profile name, at most 64 characters."
                    }
                },
                "required": ["device", "name"]
            }),
            write(),
        ),
    ];
    tools.extend(studio::tool_list());
    tools.extend(mixer::tool_list());
    tools.extend(edits::tool_list());
    tools.extend(export_tools::tool_list());
    tools.extend(script::tool_list());
    tools.extend(chapters::tool_list());
    tools.extend(cleanup::tool_list());
    tools.extend(soundboard::tool_list());
    tools.extend(voice_fx::tool_list());
    tools.extend(hits::tool_list());
    tools.extend(processing::tool_list());
    tools.extend(voice_fx_apply::tool_list());
    tools.extend(update::tool_list());
    tools
}

pub(crate) fn tool(
    name: &'static str,
    description: &'static str,
    schema: J,
    ann: ToolAnnotations,
) -> Tool {
    let J::Object(schema) = schema else {
        unreachable!("tool schemas are objects")
    };
    Tool::new(name, description, schema).with_annotations(ann)
}

pub(crate) fn read_only() -> ToolAnnotations {
    ToolAnnotations::new()
        .read_only(true)
        .destructive(false)
        .idempotent(true)
        .open_world(false)
}

pub(crate) fn write() -> ToolAnnotations {
    ToolAnnotations::new()
        .read_only(false)
        .destructive(false)
        .idempotent(false)
        .open_world(false)
}

/// A tool error with this text.
pub fn error_result(text: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(text.into())])
}

fn ok_text(text: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text.into())])
}

pub(crate) fn ok_json(value: &J) -> CallToolResult {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    ok_text(text)
}

/// Runs one tool.
pub fn call(server: &NorseVoiceMcp, name: &str, args: Option<&Args>) -> CallToolResult {
    let empty = Args::new();
    let args = args.unwrap_or(&empty);
    if is_voice_fx(name) {
        // Switched off in the service, or an older one: there is no such tool.
        match open_client(server) {
            Ok(c) if !c.experimental().voice_fx => {
                return error_result(no_such_tool(name, c.experimental()));
            }
            Ok(_) => {}
            Err(e) => return error_result(e),
        }
    }
    let result = match name {
        "list_devices" => list_devices(server),
        "get_device_state" => get_device_state(server, args),
        "set_setting" => set_setting(server, args),
        "mute" => mute(server, args),
        "get_kept_settings" => get_kept_settings(server, args),
        "list_profiles" => list_profiles(server),
        "apply_profile" => apply_profile(server, args),
        "save_profile" => save_profile(server, args),
        other => {
            match studio::call(server, other, args)
                .or_else(|| mixer::call(server, other, args))
                .or_else(|| edits::call(server, other, args))
                .or_else(|| export_tools::call(server, other, args))
                .or_else(|| script::call(server, other, args))
                .or_else(|| chapters::call(server, other, args))
                .or_else(|| cleanup::call(server, other, args))
                .or_else(|| soundboard::call(server, other, args))
                .or_else(|| voice_fx::call(server, other, args))
                .or_else(|| hits::call(server, other, args))
                .or_else(|| processing::call(server, other, args))
                .or_else(|| voice_fx_apply::call(server, other, args))
                .or_else(|| update::call(server, other, args))
            {
                Some(r) => r,
                None => Err(no_such_tool(other, server.experimental())),
            }
        }
    };
    result.unwrap_or_else(error_result)
}

fn no_such_tool(name: &str, experimental: nv_ipc::Experimental) -> String {
    let tools: Vec<String> = tool_list_for(experimental)
        .iter()
        .map(|t| t.name.to_string())
        .collect();
    format!(
        "There is no tool called {name:?} in Norse Voice. The tools are: {}.",
        tools.join(", ")
    )
}

pub(crate) fn missing(name: &str) -> String {
    format!("The argument {name:?} is missing. See the tool's input schema for what it takes.")
}

pub(crate) fn str_arg<'a>(args: &'a Args, name: &str) -> Result<&'a str, String> {
    match args.get(name) {
        Some(J::String(s)) if !s.trim().is_empty() => Ok(s.trim()),
        Some(J::String(_)) => Err(format!("The argument {name:?} is empty; give a value.")),
        Some(_) => Err(format!("The argument {name:?} must be text.")),
        None => Err(missing(name)),
    }
}

/// Connects a raw [`nv_ipc::Client`] to the service socket.
pub(crate) fn open_client(server: &NorseVoiceMcp) -> Result<Client, String> {
    let path = match server.socket() {
        Some(p) => Some(p.to_owned()),
        None => nv_ipc::socket_path(),
    };
    let Some(path) = path else {
        return Err(
            "Norse Voice's service cannot be found: XDG_RUNTIME_DIR is not set, so \
             there is no socket to talk to. Nothing was changed. Start the assistant from the \
             desktop session, or give norse-voice-mcp --socket <path>."
                .into(),
        );
    };
    Client::connect_to(&path, crate::CLIENT_NAME).map_err(|e| {
        format!(
            "Norse Voice's service (norse-voiced) did not answer at {}: {e}. Nothing was \
             changed. Start it with `systemctl --user enable --now norse-voiced` (or run \
             norse-voiced in a terminal) and try again.",
            path.display()
        )
    })
}

/// One connection to the service for one tool call.
pub(crate) struct Conn(Client);

impl Conn {
    pub(crate) fn open(server: &NorseVoiceMcp) -> Result<Conn, String> {
        open_client(server).map(Conn)
    }

    pub(crate) fn call(&mut self, req: &Request) -> Result<Response, String> {
        match self.0.call(req) {
            Ok(Response::Error { message }) => Err(message),
            Ok(r) => Ok(r),
            Err(e) => Err(format!(
                "The connection to Norse Voice's service broke: {e}. The change may or may not \
                 have happened; call get_device_state or studio_status to check before trying again."
            )),
        }
    }

    fn state(&mut self, device: &str) -> Result<(DeviceSummary, Vec<ParamState>), String> {
        match self.call(&Request::State {
            device: device.into(),
        })? {
            Response::State { device, params } => Ok((device, params)),
            other => Err(unexpected(&other)),
        }
    }

    fn profiles(&mut self) -> Result<Vec<ProfileSummary>, String> {
        match self.call(&Request::Profiles)? {
            Response::Profiles { profiles } => Ok(profiles),
            other => Err(unexpected(&other)),
        }
    }
}

pub(crate) fn unexpected(r: &Response) -> String {
    eprintln!("norse-voice-mcp: unexpected response from service: {r:?}");
    "Norse Voice's service gave an unexpected answer. The service and norse-voice-mcp may be \
     different versions; update both and try again."
        .into()
}

fn list_devices(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let devices = match c.call(&Request::Devices)? {
        Response::Devices { devices } => devices,
        other => return Err(unexpected(&other)),
    };
    let list: Vec<J> = devices.iter().map(device_json).collect();
    Ok(ok_json(&json!({
        "devices": list,
        "note": if devices.is_empty() {
            "No microphone is connected. Plug one in, or start the service with --sim for a simulated one."
        } else {
            "Call get_device_state with a device id to see its settings."
        }
    })))
}

fn device_json(d: &DeviceSummary) -> J {
    let mut o = json!({
        "id": d.id,
        "name": d.name,
        "model": d.model,
        "firmware": d.firmware,
        "simulated": d.simulated,
        "controllable": d.controllable,
        "allowed_capabilities": d.allowed,
        "profile": d.profile,
        "edited_since_profile": d.edited,
        "not_controllable_because": d.reason,
    });
    if let Some(k) = &d.kept {
        o["kept_settings"] = kept_json(k);
    }
    o
}

/// A value in a settings difference: a choice by name, else as is.
fn kept_value(choices: &[String], v: Value) -> J {
    match v {
        Value::Bool(b) => json!(b),
        // A choice may arrive as a whole number (JSON has no choices).
        Value::Choice(_) | Value::Number(_) if !choices.is_empty() => {
            let i = match v {
                Value::Choice(i) => Some(usize::from(i)),
                Value::Number(n) if n >= 0.0 && n.fract() == 0.0 => Some(n as usize),
                _ => None,
            };
            i.and_then(|i| choices.get(i))
                .map_or_else(|| json!(v.to_string()), |c| json!(c))
        }
        Value::Number(n) => json!(fmt_num(n).parse::<f64>().unwrap_or(f64::from(n))),
        Value::Choice(c) => json!(c),
    }
}

fn kept_json(k: &nv_ipc::KeptStatus) -> J {
    json!({
        "state": k.state,
        "message": k.message,
    })
}

fn get_kept_settings(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let device = str_arg(args, "device")?;
    let mut c = Conn::open(server)?;
    let devices = match c.call(&Request::Devices)? {
        Response::Devices { devices } => devices,
        other => return Err(unexpected(&other)),
    };
    let Some(d) = devices.iter().find(|d| d.id == device) else {
        return Err(format!(
            "No device called {device} is connected. Call list_devices to see the ids."
        ));
    };
    let Some(k) = &d.kept else {
        return Ok(ok_json(&json!({
            "device": device_json(d),
            "kept_settings": J::Null,
            "note": format!(
                "Norse Voice keeps no settings for {}: either it keeps its own settings, or it \
                 has not connected as a controllable device yet.",
                d.name
            ),
        })));
    };
    let differences: Vec<J> = k
        .differences
        .iter()
        .map(|x| {
            json!({
                "setting": x.param,
                "label": x.label,
                "norse_voice": kept_value(&x.choices, x.mine),
                "on_microphone": kept_value(&x.choices, x.on_device),
            })
        })
        .collect();
    let conflict = k.state == nv_ipc::KeptState::Conflict;
    Ok(ok_json(&json!({
        "device": device_json(d),
        "kept_settings": kept_json(k),
        "differences": differences,
        "choices": if conflict {
            json!([
                { "id": "use-mine", "label": "Use my Norse Voice settings" },
                { "id": "keep-device", "label": "Keep what's on the microphone" },
            ])
        } else {
            json!([])
        },
        "note": if conflict {
            "Nothing was written. Only the person chooses: tell them, and they pick one of the \
             two choices in the Norse Voice window (or with `norse-voice-ctl resolve-settings`). \
             Do not change these settings with set_setting to get around the choice."
        } else {
            "Nothing to choose."
        },
    })))
}

fn param_json(p: &ParamState) -> J {
    let mut o = Map::new();
    o.insert("id".into(), json!(p.id));
    o.insert("label".into(), json!(p.label));
    o.insert("capability".into(), json!(p.capability));
    match p.kind {
        ParamKind::Toggle => {
            o.insert("kind".into(), json!("toggle"));
        }
        ParamKind::Range {
            min,
            max,
            step,
            unit,
        } => {
            o.insert("kind".into(), json!("number"));
            o.insert("min".into(), json!(min));
            o.insert("max".into(), json!(max));
            o.insert("step".into(), json!(step));
            o.insert("unit".into(), json!(unit.suffix().trim()));
            if let Some(s) = limits::max_step(&p.kind) {
                o.insert(
                    "max_change_per_call".into(),
                    json!(fmt_num(s).parse::<f64>().ok()),
                );
            }
        }
        ParamKind::Choice => {
            o.insert("kind".into(), json!("choice"));
            o.insert("choices".into(), json!(p.choices));
        }
    }
    let value = match p.value {
        None => J::Null,
        Some(Value::Bool(b)) => json!(b),
        Some(Value::Number(n)) => json!(fmt_num(n).parse::<f64>().unwrap_or(f64::from(n))),
        Some(Value::Choice(c)) => match p.choices.get(usize::from(c)) {
            Some(name) => json!(name),
            None => json!(c),
        },
    };
    o.insert("value".into(), value);
    o.insert("writable".into(), json!(p.writable));
    o.insert(
        "verification".into(),
        json!(verification_name(p.verification)),
    );
    J::Object(o)
}

fn get_device_state(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let device = str_arg(args, "device")?;
    let mut c = Conn::open(server)?;
    let (summary, params) = c.state(device)?;
    let note = if summary.controllable {
        "Only settings with writable = true can be changed. Values of choices are shown by name."
            .to_owned()
    } else {
        format!(
            "This device is detected but Norse Voice cannot control it, so nothing on it can be \
             changed. {}",
            summary
                .reason
                .as_deref()
                .unwrap_or("Its settings are not verified against our own captures yet.")
        )
    };
    Ok(ok_json(&json!({
        "device": device_json(&summary),
        "settings": params.iter().map(param_json).collect::<Vec<_>>(),
        "note": note,
    })))
}

/// Checks and writes one value; shared by `set_setting` and `mute`.
fn write_param(
    server: &NorseVoiceMcp,
    c: &mut Conn,
    summary: &DeviceSummary,
    param: &ParamState,
    value: Value,
) -> Result<CallToolResult, String> {
    limits::check_writable(param, &summary.name)?;
    limits::check_step(param, value)?;
    server.take_write()?;
    let read = match c.call(&Request::Set {
        device: summary.id.clone(),
        param: param.id.clone(),
        value,
    })? {
        Response::Set { value } => value,
        other => return Err(unexpected(&other)),
    };
    let show = |v: Option<Value>| match v {
        None => "unknown".to_owned(),
        Some(Value::Bool(true)) => "on".into(),
        Some(Value::Bool(false)) => "off".into(),
        Some(Value::Number(n)) => with_unit(n, unit_of(&param.kind)),
        Some(Value::Choice(i)) => param
            .choices
            .get(usize::from(i))
            .cloned()
            .unwrap_or_else(|| format!("choice {i}")),
    };
    Ok(ok_text(format!(
        "{label} on {name} ({id}) is now {now} (was {was}); the device reports it back.",
        label = param.label,
        name = summary.name,
        id = summary.id,
        now = show(Some(read)),
        was = show(param.value),
    )))
}

fn set_setting(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let device = str_arg(args, "device")?;
    let param = str_arg(args, "param")?;
    let raw = args.get("value").ok_or_else(|| missing("value"))?;
    let mut c = Conn::open(server)?;
    let (summary, params) = c.state(device)?;
    let Some(p) = params.iter().find(|p| p.id == param) else {
        let ids: Vec<&str> = params.iter().map(|p| p.id.as_str()).collect();
        return Err(format!(
            "{} has no setting called {param:?}. Its settings are: {}. Call get_device_state for \
             details.",
            summary.name,
            ids.join(", ")
        ));
    };
    let value = limits::resolve_value(p, raw)?;
    write_param(server, &mut c, &summary, p, value)
}

fn mute(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let device = str_arg(args, "device")?;
    let on = match args.get("on") {
        Some(J::Bool(b)) => *b,
        Some(_) => {
            return Err("The argument \"on\" must be true (mute) or false (unmute).".into());
        }
        None => return Err(missing("on")),
    };
    let mut c = Conn::open(server)?;
    let (summary, params) = c.state(device)?;
    let Some(p) = limits::find_mute(&params) else {
        return Err(format!(
            "{} has no mute control that Norse Voice knows, so nothing was changed. Mute it on the \
             device itself or in the system's sound settings.",
            summary.name
        ));
    };
    if !p.writable && p.verification == nv_core::Verification::ReadVerified {
        let now = match p.value {
            Some(Value::Bool(true)) => "muted",
            Some(Value::Bool(false)) => "not muted",
            _ => "unknown",
        };
        return Err(format!(
            "{} is muted and unmuted only with its own control (the PodMic USB's wheel); Norse \
             Voice shows the mute state but never changes it. Nothing was changed. It is {now} \
             now. Ask the person to press the wheel, or mute the input in the system's sound \
             settings.",
            summary.name
        ));
    }
    write_param(server, &mut c, &summary, p, Value::Bool(on))
}

fn list_profiles(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let profiles = c.profiles()?;
    let list: Vec<J> = profiles
        .iter()
        .map(|p| json!({ "name": p.name, "model": p.device, "default_for_model": p.default }))
        .collect();
    Ok(ok_json(&json!({
        "profiles": list,
        "note": if profiles.is_empty() {
            "No profiles are saved yet. save_profile saves a device's current settings under a new name."
        } else {
            "apply_profile applies one to a device of the same model."
        }
    })))
}

fn apply_profile(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let device = str_arg(args, "device")?;
    let name = str_arg(args, "name")?;
    let mut c = Conn::open(server)?;
    let profiles = c.profiles()?;
    let Some(profile) = profiles
        .iter()
        .find(|p| p.name.trim().eq_ignore_ascii_case(name))
    else {
        return Err(format!(
            "There is no profile called {name:?}. Call list_profiles to see the saved ones."
        ));
    };
    let (summary, _) = c.state(device)?;
    if profile.device != summary.model {
        return Err(format!(
            "The profile {:?} is for the {} model, and {} is a {}. Choose a profile made for it.",
            profile.name, profile.device, summary.name, summary.model
        ));
    }
    server.take_write()?;
    match c.call(&Request::ApplyProfile {
        device: device.into(),
        name: name.into(),
    })? {
        Response::Applied { applied, skipped } => {
            let mut text = format!(
                "Applied the profile {name:?} to {device}: {applied} settings now match it."
            );
            if !skipped.is_empty() {
                text.push_str(" Skipped:");
                for (param, why) in &skipped {
                    text.push_str(&format!("\n- {param}: {why}"));
                }
            }
            Ok(ok_text(text))
        }
        other => Err(unexpected(&other)),
    }
}

fn save_profile(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let device = str_arg(args, "device")?;
    let name = str_arg(args, "name")?;
    if name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err(
            "The profile was not saved: a profile name can be at most 64 characters without line \
             breaks or control characters."
                .into(),
        );
    }
    let mut c = Conn::open(server)?;
    let existing = c.profiles()?;
    limits::check_new_profile_name(&existing, name)?;
    let _ = c.state(device)?;
    server.take_write()?;
    // The check above gives the early, friendly answer; `create_only` makes the service refuse
    // an existing name too, so a profile made in between (by the person, or another client) is
    // never overwritten (D6).
    match c.call(&Request::SaveProfile {
        device: device.into(),
        name: name.into(),
        create_only: true,
    })? {
        Response::Saved { name } => Ok(ok_text(format!(
            "Saved the current settings of {device} as the new profile {name:?}."
        ))),
        other => Err(unexpected(&other)),
    }
}
