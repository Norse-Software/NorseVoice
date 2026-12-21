//! Voice effect CLI commands (`norse-voice-ctl voice-fx ...`, D17.56, VX5).
//!
//! Every rule (what may be switched on, the 25 ms of delay, the fault handling) lives in the
//! service. This module parses arguments, asks, and prints. The one thing it keeps itself is
//! the memory of a "hold" (see [`run_hold_start`]): the service cannot know that a key is
//! held, so the CLI writes down what was there before in a small file next to the socket.

use crate::args::{GlobalFlags, parse_global_flag, take_flag_value};
use crate::{json_line, unexpected};
use nv_ipc::{
    Client, Event, Request, Response, StudioCaller, VoiceFxChannel, VoiceFxEffectInfo,
    VoiceFxParamInfo, VoiceFxStatus,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const VOICE_FX_HELP: &str = "\
norse-voice-ctl voice-fx: voice effects (one effect per mixer channel)

Usage: norse-voice-ctl [--json] voice-fx [status] [--channel <id>]
       norse-voice-ctl [--json] voice-fx <command> ...

Without --channel, a command applies to every channel that shapes sound.

Commands:
  status [--channel <id>]         Per channel: effect, on or off, amount, delay, and any fault
  list                            The effects to choose from, ready-made and your own
  set <effect> [--amount <0-100>] [--channel <id>] [--keep-off]
                                  Choose an effect and switch it on. With --keep-off only choose it
                                  (the on/off switch stays as it is)
  on [<effect>] [--channel <id>]  Switch on the effect that is chosen (or choose <effect> first)
  off [--channel <id>]            Switch the effect off (always allowed)
  toggle [<effect>] [--channel <id>]
                                  On if it is off, off if it is on. With <effect>: off only when
                                  that effect is the one running
  amount <0-100> [--channel <id>] Move the one slider (50 is the effect's own setting)
  hold-start [<effect>] [--channel <id>]
                                  For a key that works while held: remember how things are, then
                                  switch the effect on
  hold-stop [--channel <id>]      Put back exactly what hold-start found, including off
  save <id> --name <text> [--channel <id>] [--overwrite]
                                  Save the effect of a channel as your own
  delete <id>                     Delete an effect you saved
  retry                           Switch voice effects on again after they failed too often

An effect is chosen by id: see 'voice-fx list'. If nothing is running, 'hold-stop' does nothing and
says so. If 'hold-stop' never runs (a lost key release), the effect stays on until you run
'voice-fx off' or 'voice-fx toggle'.
";

/// `help` without the commands of voice effects, for a service that has them switched off
/// (D17.58): each entry and the lines that belong to it.
pub fn without_voice_fx(help: &str) -> String {
    let mut out = String::with_capacity(help.len());
    let mut skipping = false;
    for line in help.split_inclusive('\n') {
        let entry = line.strip_prefix("  ").unwrap_or(line);
        // A line that is indented further belongs to the entry above it.
        if !(line.starts_with("  ") && entry.starts_with(' ')) {
            skipping = ["voice-fx ", "apply-effect ", "studio apply-effect "]
                .iter()
                .any(|name| entry.starts_with(name));
        }
        if !skipping {
            out.push_str(line);
        }
    }
    out
}

/// A parsed `voice-fx` command.
#[derive(Debug, PartialEq)]
pub enum VoiceFxCommand {
    Help,
    Status {
        channel: Option<String>,
    },
    List,
    Set {
        effect: String,
        amount: Option<f32>,
        channel: Option<String>,
        keep_off: bool,
    },
    On {
        effect: Option<String>,
        channel: Option<String>,
    },
    Off {
        channel: Option<String>,
    },
    Toggle {
        effect: Option<String>,
        channel: Option<String>,
    },
    Amount {
        amount: f32,
        channel: Option<String>,
    },
    HoldStart {
        effect: Option<String>,
        channel: Option<String>,
    },
    HoldStop {
        channel: Option<String>,
    },
    Save {
        id: String,
        name: String,
        channel: Option<String>,
        overwrite: bool,
    },
    Delete {
        id: String,
    },
    Retry,
}

#[derive(Default)]
struct Flags {
    pos: Vec<String>,
    channel: Option<String>,
    amount: Option<String>,
    name: Option<String>,
    keep_off: bool,
    overwrite: bool,
}

fn parse_flags(sub: &str, tokens: Vec<String>, allowed: &[&str]) -> Result<Flags, String> {
    let mut f = Flags::default();
    let mut it = tokens.into_iter();
    while let Some(t) = it.next() {
        if !t.starts_with("--") {
            f.pos.push(t);
            continue;
        }
        let known = |name: &str| allowed.contains(&name);
        if known("--channel")
            && let Some(v) = take_flag_value(&t, "--channel", &mut it, "a channel id")?
        {
            f.channel = Some(v);
        } else if known("--amount")
            && let Some(v) = take_flag_value(&t, "--amount", &mut it, "a number from 0 to 100")?
        {
            f.amount = Some(v);
        } else if known("--name")
            && let Some(v) = take_flag_value(&t, "--name", &mut it, "a name")?
        {
            f.name = Some(v);
        } else if known("--keep-off") && t == "--keep-off" {
            f.keep_off = true;
        } else if known("--overwrite") && t == "--overwrite" {
            f.overwrite = true;
        } else {
            return Err(format!(
                "Unknown option '{}' for 'voice-fx {sub}'. Run 'norse-voice-ctl voice-fx --help' to see the options.",
                t.split('=').next().unwrap_or(&t)
            ));
        }
    }
    Ok(f)
}

fn parse_amount(raw: &str) -> Result<f32, String> {
    match raw.trim().parse::<f32>() {
        Ok(v) if v.is_finite() && (0.0..=100.0).contains(&v) => Ok(v),
        _ => Err(format!(
            "'{raw}' is not an amount. Use a number from 0 to 100 (50 is the effect's own setting)."
        )),
    }
}

fn max_pos(sub: &str, usage: &str, pos: &[String], max: usize) -> Result<(), String> {
    if pos.len() > max {
        return Err(format!(
            "'voice-fx {sub}' got too many arguments. Usage: norse-voice-ctl voice-fx {usage}"
        ));
    }
    Ok(())
}

/// Parses what follows `voice-fx`.
pub fn parse_voice_fx_args<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<VoiceFxCommand, String> {
    let mut tokens = Vec::new();
    while let Some(t) = args.next() {
        if parse_global_flag(&t, &mut args, globals)? {
            continue;
        }
        tokens.push(t);
    }
    if globals.help {
        return Ok(VoiceFxCommand::Help);
    }
    let sub = match tokens.first() {
        Some(t) if !t.starts_with("--") => tokens.remove(0),
        _ => "status".to_owned(),
    };
    let sub = sub.as_str();
    let ch = &["--channel"][..];
    Ok(match sub {
        "help" => VoiceFxCommand::Help,
        "status" => {
            let f = parse_flags(sub, tokens, ch)?;
            max_pos(sub, "status [--channel <id>]", &f.pos, 0)?;
            VoiceFxCommand::Status { channel: f.channel }
        }
        "list" => {
            let f = parse_flags(sub, tokens, &[])?;
            max_pos(sub, "list", &f.pos, 0)?;
            VoiceFxCommand::List
        }
        "set" => {
            let usage = "set <effect> [--amount <0-100>] [--channel <id>] [--keep-off]";
            let f = parse_flags(sub, tokens, &["--channel", "--amount", "--keep-off"])?;
            max_pos(sub, usage, &f.pos, 1)?;
            let Some(effect) = f.pos.into_iter().next() else {
                return Err(format!(
                    "'voice-fx set' needs an effect. Usage: norse-voice-ctl voice-fx {usage}. \
                     See the effects with 'norse-voice-ctl voice-fx list'."
                ));
            };
            let amount = f.amount.as_deref().map(parse_amount).transpose()?;
            VoiceFxCommand::Set {
                effect,
                amount,
                channel: f.channel,
                keep_off: f.keep_off,
            }
        }
        "on" | "toggle" | "hold-start" => {
            let usage = format!("{sub} [<effect>] [--channel <id>]");
            let f = parse_flags(sub, tokens, ch)?;
            max_pos(sub, &usage, &f.pos, 1)?;
            let effect = f.pos.into_iter().next();
            let channel = f.channel;
            match sub {
                "on" => VoiceFxCommand::On { effect, channel },
                "toggle" => VoiceFxCommand::Toggle { effect, channel },
                _ => VoiceFxCommand::HoldStart { effect, channel },
            }
        }
        "off" | "hold-stop" => {
            let f = parse_flags(sub, tokens, ch)?;
            max_pos(sub, &format!("{sub} [--channel <id>]"), &f.pos, 0)?;
            if sub == "off" {
                VoiceFxCommand::Off { channel: f.channel }
            } else {
                VoiceFxCommand::HoldStop { channel: f.channel }
            }
        }
        "amount" => {
            let usage = "amount <0-100> [--channel <id>]";
            let f = parse_flags(sub, tokens, ch)?;
            max_pos(sub, usage, &f.pos, 1)?;
            let Some(raw) = f.pos.first() else {
                return Err(format!(
                    "'voice-fx amount' needs a number from 0 to 100. Usage: norse-voice-ctl voice-fx {usage}"
                ));
            };
            VoiceFxCommand::Amount {
                amount: parse_amount(raw)?,
                channel: f.channel,
            }
        }
        "save" => {
            let usage = "save <id> --name <text> [--channel <id>] [--overwrite]";
            let f = parse_flags(sub, tokens, &["--channel", "--name", "--overwrite"])?;
            max_pos(sub, usage, &f.pos, 1)?;
            let (Some(id), Some(name)) = (f.pos.first().cloned(), f.name) else {
                return Err(format!(
                    "'voice-fx save' needs an id and --name. Usage: norse-voice-ctl voice-fx {usage}"
                ));
            };
            VoiceFxCommand::Save {
                id,
                name,
                channel: f.channel,
                overwrite: f.overwrite,
            }
        }
        "delete" => {
            let f = parse_flags(sub, tokens, &[])?;
            max_pos(sub, "delete <id>", &f.pos, 1)?;
            let Some(id) = f.pos.into_iter().next() else {
                return Err(
                    "'voice-fx delete' needs the id of a saved effect. Usage: norse-voice-ctl voice-fx delete <id>"
                        .into(),
                );
            };
            VoiceFxCommand::Delete { id }
        }
        "retry" => {
            let f = parse_flags(sub, tokens, &[])?;
            max_pos(sub, "retry", &f.pos, 0)?;
            VoiceFxCommand::Retry
        }
        other => {
            return Err(format!(
                "Unknown voice-fx command '{other}'. Run 'norse-voice-ctl voice-fx --help' for the list."
            ));
        }
    })
}

// ----- Output -----

fn amount_text(v: f32) -> String {
    format!("{v:.0}")
}

/// One line per channel (and one more for a fault).
fn channel_text(c: &VoiceFxChannel) -> String {
    let name = if c.label.is_empty() || c.label == c.channel {
        c.channel.clone()
    } else {
        format!("{} ({})", c.channel, c.label)
    };
    let Some(effect) = &c.effect else {
        return format!("{name}: no effect chosen");
    };
    let shown = c.name.clone().unwrap_or_else(|| effect.clone());
    let state = if c.on { "on" } else { "off" };
    let mut line = format!("{name}: {shown}, {state}");
    if effect != "custom" {
        let label = c.amount_label.as_deref().unwrap_or("Amount");
        line.push_str(&format!(", {label} {}", amount_text(c.amount)));
    }
    if c.latency_ms > 0.0 {
        line.push_str(&format!(", delay {} ms", amount_text(c.latency_ms)));
    }
    if let Some(f) = &c.fault {
        line.push_str(&format!("\n  Fault: {}", f.message));
    }
    line
}

fn status_text(s: &VoiceFxStatus) -> String {
    let mut lines: Vec<String> = s.channels.iter().map(channel_text).collect();
    if lines.is_empty() {
        lines.push("No channel shapes sound now.".into());
    }
    if !s.available {
        lines.push(format!(
            "Voice effects are not available{}. Run 'norse-voice-ctl voice-fx retry' to try again.",
            s.reason
                .as_deref()
                .map(|r| format!(": {r}"))
                .unwrap_or_default()
        ));
    }
    lines.join("\n")
}

fn effects_text(effects: &[VoiceFxEffectInfo]) -> String {
    if effects.is_empty() {
        return "No voice effects.".into();
    }
    effects
        .iter()
        .map(|e| {
            let kind = if e.builtin { "" } else { " (yours)" };
            format!("{}  {}{kind}  {}", e.id, e.name, e.description)
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn print_status(out: &mut impl Write, json: bool, s: &VoiceFxStatus) -> io::Result<()> {
    if json {
        json_line(out, s)
    } else {
        writeln!(out, "{}", status_text(s))
    }
}

/// A line for `watch`.
pub fn format_voice_fx_event(event: &Event) -> Option<String> {
    Some(match event {
        Event::VoiceFxChanged { status, .. } => {
            let on = status.channels.iter().filter(|c| c.on).count();
            format!(
                "Voice effects changed: {on} of {} {} on",
                status.channels.len(),
                if status.channels.len() == 1 {
                    "channel"
                } else {
                    "channels"
                }
            )
        }
        Event::VoiceFxFault { channel, fault } => {
            format!("{channel}: voice effect failed: {}", fault.message)
        }
        Event::VoiceFxEffectsChanged { effects } => {
            format!("Voice effects list changed: {} effects", effects.len())
        }
        _ => return None,
    })
}

// ----- Talking to the service -----

fn fetch_status(client: &mut Client, channel: Option<&str>) -> io::Result<VoiceFxStatus> {
    match client.call(&Request::VoiceFxStatus {
        channel: channel.map(str::to_owned),
    })? {
        Response::VoiceFx { status, .. } => Ok(status),
        other => unexpected(other),
    }
}

fn send_set(
    client: &mut Client,
    channel: Option<&str>,
    effect: Option<String>,
    amount: Option<f32>,
    params: BTreeMap<String, f32>,
    on: Option<bool>,
) -> io::Result<VoiceFxStatus> {
    match client.call(&Request::VoiceFxSet {
        channel: channel.map(str::to_owned),
        effect,
        amount,
        params,
        on,
        by: StudioCaller::User,
    })? {
        Response::VoiceFx { status, .. } => Ok(status),
        other => unexpected(other),
    }
}

fn no_effect_error(missing: &[String], channel_given: bool) -> io::Error {
    let which = if missing.len() == 1 && channel_given {
        format!("'{}' has", missing[0])
    } else {
        "No channel has".to_owned()
    };
    io::Error::other(format!(
        "{which} a voice effect chosen yet. Choose one with 'norse-voice-ctl voice-fx set <effect>' \
         (see 'voice-fx list'), or give one: 'voice-fx on <effect>'."
    ))
}

/// Whether the channel's chosen effect is `id`: a ready-made one, or a saved one (which the
/// service reports as "custom" with the saved effect's id beside it).
fn chosen_is(c: &VoiceFxChannel, id: &str) -> bool {
    c.effect.as_deref() == Some(id) || c.custom.as_deref() == Some(id)
}

/// The channels a command works on, from the service. A channel that does not exist is an error.
fn targets(client: &mut Client, channel: Option<&str>) -> io::Result<Vec<VoiceFxChannel>> {
    let status = fetch_status(client, channel)?;
    let mut channels = status.channels;
    if let Some(c) = channel {
        channels.retain(|x| x.channel == c);
    }
    if channels.is_empty() {
        return Err(io::Error::other(match channel {
            Some(c) => format!(
                "There is no mixer channel '{c}' that shapes sound now. See 'norse-voice-ctl voice-fx status'."
            ),
            None => "No channel shapes sound now. Connect a microphone first.".into(),
        }));
    }
    Ok(channels)
}

/// Runs a `voice-fx` command against an open [`Client`]. `socket` is where the hold memory lives.
pub fn run_voice_fx(
    cmd: VoiceFxCommand,
    client: &mut Client,
    socket: Option<&Path>,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    match cmd {
        VoiceFxCommand::Help => write!(out, "{VOICE_FX_HELP}"),
        VoiceFxCommand::Status { channel } => {
            if channel.is_some() {
                // The same clear error as the other commands for a channel that is not there.
                targets(client, channel.as_deref())?;
            }
            let s = fetch_status(client, channel.as_deref())?;
            print_status(out, json, &s)
        }
        VoiceFxCommand::List => match client.call(&Request::VoiceFxList)? {
            Response::VoiceFxEffects { effects, params } => {
                if json {
                    json_line(
                        out,
                        &serde_json::json!({ "effects": effects, "params": params }),
                    )
                } else {
                    writeln!(out, "{}", effects_text(&effects))?;
                    writeln!(out, "{}", params_note(&params))
                }
            }
            other => unexpected(other),
        },
        VoiceFxCommand::Set {
            effect,
            amount,
            channel,
            keep_off,
        } => {
            forget_hold(socket, channel.as_deref());
            // "off" is a way to say "switch it off", not an effect to switch on.
            let (effect, on) = if effect == "off" {
                (None, Some(false))
            } else {
                (Some(effect), (!keep_off).then_some(true))
            };
            let s = send_set(
                client,
                channel.as_deref(),
                effect,
                amount,
                BTreeMap::new(),
                on,
            )?;
            print_status(out, json, &s)
        }
        VoiceFxCommand::Off { channel } => {
            forget_hold(socket, channel.as_deref());
            let s = send_set(
                client,
                channel.as_deref(),
                None,
                None,
                BTreeMap::new(),
                Some(false),
            )?;
            print_status(out, json, &s)
        }
        VoiceFxCommand::Amount { amount, channel } => {
            let s = send_set(
                client,
                channel.as_deref(),
                None,
                Some(amount),
                BTreeMap::new(),
                None,
            )?;
            print_status(out, json, &s)
        }
        VoiceFxCommand::On { effect, channel } => {
            forget_hold(socket, channel.as_deref());
            switch_on(client, effect, channel.as_deref(), json, out)
        }
        VoiceFxCommand::Toggle { effect, channel } => {
            forget_hold(socket, channel.as_deref());
            let chans = targets(client, channel.as_deref())?;
            let running =
                |c: &VoiceFxChannel| c.on && effect.as_ref().is_none_or(|e| chosen_is(c, e));
            if chans.iter().any(running) {
                // Off for the channels that run it; with no <effect> that is every channel.
                let mut last = None;
                for c in chans.iter().filter(|c| running(c)) {
                    last = Some(send_set(
                        client,
                        Some(&c.channel),
                        None,
                        None,
                        BTreeMap::new(),
                        Some(false),
                    )?);
                }
                let _ = last;
                let s = fetch_status(client, channel.as_deref())?;
                print_status(out, json, &s)
            } else {
                switch_on(client, effect, channel.as_deref(), json, out)
            }
        }
        VoiceFxCommand::HoldStart { effect, channel } => {
            run_hold_start(client, socket, effect, channel.as_deref(), json, out)
        }
        VoiceFxCommand::HoldStop { channel } => {
            run_hold_stop(client, socket, channel.as_deref(), json, out)
        }
        VoiceFxCommand::Save {
            id,
            name,
            channel,
            overwrite,
        } => match client.call(&Request::VoiceFxSave {
            id: id.clone(),
            name,
            channel,
            params: BTreeMap::new(),
            overwrite,
            by: StudioCaller::User,
        })? {
            Response::VoiceFxEffects { effects, .. } => {
                if json {
                    json_line(out, &effects)
                } else {
                    writeln!(out, "Saved the voice effect '{id}'.")
                }
            }
            other => unexpected(other),
        },
        VoiceFxCommand::Delete { id } => {
            match client.call(&Request::VoiceFxDelete { id: id.clone() })? {
                Response::VoiceFxEffects { effects, .. } => {
                    if json {
                        json_line(out, &effects)
                    } else {
                        writeln!(out, "Deleted the voice effect '{id}'.")
                    }
                }
                other => unexpected(other),
            }
        }
        VoiceFxCommand::Retry => match client.call(&Request::VoiceFxRetry)? {
            Response::VoiceFx { status, .. } => print_status(out, json, &status),
            other => unexpected(other),
        },
    }
}

fn params_note(params: &[VoiceFxParamInfo]) -> String {
    format!(
        "{} settings are available to the Advanced view and the assistant; see --json.",
        params.len()
    )
}

/// Switches on the chosen effect (or `effect`) on the channels that have one.
fn switch_on(
    client: &mut Client,
    effect: Option<String>,
    channel: Option<&str>,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let chans = targets(client, channel)?;
    let mut skipped = Vec::new();
    let mut done = false;
    for c in &chans {
        if effect.is_none() && c.effect.is_none() {
            skipped.push(c.channel.clone());
            continue;
        }
        send_set(
            client,
            Some(&c.channel),
            effect.clone(),
            None,
            BTreeMap::new(),
            Some(true),
        )?;
        done = true;
    }
    if !done {
        return Err(no_effect_error(&skipped, channel.is_some()));
    }
    let s = fetch_status(client, channel)?;
    if !json {
        for c in &skipped {
            writeln!(out, "{c}: left alone, no effect chosen")?;
        }
    }
    print_status(out, json, &s)
}

// ----- Hold -----

/// What a channel was like before `hold-start`, and what the hold switched on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Held {
    was_on: bool,
    was_effect: Option<String>,
    was_custom: Option<String>,
    was_amount: f32,
    was_params: BTreeMap<String, f32>,
    /// The effect the hold switched on. If the channel is not this, and on, the person changed
    /// it meanwhile and `hold-stop` leaves it alone.
    held_effect: String,
}

#[derive(Default, Serialize, Deserialize)]
struct HoldFile {
    channels: BTreeMap<String, Held>,
}

fn hold_path(socket: Option<&Path>) -> io::Result<PathBuf> {
    let dir = match socket {
        Some(s) => s.parent().map(Path::to_path_buf),
        None => nv_ipc::socket_dir(),
    };
    dir.map(|d| d.join("voice-fx-hold.json")).ok_or_else(|| {
        io::Error::other(
            "XDG_RUNTIME_DIR is not set, so there is nowhere to remember a hold. \
             Use 'voice-fx on' and 'voice-fx off' instead.",
        )
    })
}

/// How long `hold-stop` waits for a `hold-start` that has not begun yet. A quick tap starts both
/// programs almost at once, and the one for the release may be first.
const HOLD_GRACE: Duration = Duration::from_millis(400);

/// Held for a whole hold-start or hold-stop, so a quick tap never runs them into each other. The
/// kernel lets go of it when the program ends, however it ends.
fn lock_hold(path: &Path) -> io::Result<std::fs::File> {
    let f = std::fs::File::create(path.with_extension("lock"))?;
    f.lock()?;
    Ok(f)
}

fn read_hold(path: &Path) -> HoldFile {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_hold(path: &Path, f: &HoldFile) -> io::Result<()> {
    if f.channels.is_empty() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(f).map_err(io::Error::other)?)?;
    std::fs::rename(&tmp, path)
}

/// Any command that sets the effect itself ends a hold on those channels: the person decided.
fn forget_hold(socket: Option<&Path>, channel: Option<&str>) {
    let Ok(path) = hold_path(socket) else { return };
    let mut f = read_hold(&path);
    if f.channels.is_empty() {
        return;
    }
    match channel {
        Some(c) => {
            f.channels.remove(c);
        }
        None => f.channels.clear(),
    }
    let _ = write_hold(&path, &f);
}

/// Remembers how each channel is, then switches the effect on.
///
/// The memory is `voice-fx-hold.json` next to the socket in the runtime folder, so it goes at
/// logout or reboot. A second `hold-start` while the first is still in force (the same effect on)
/// keeps the first memory, so a repeated key press never makes "on" look like the old state.
/// A hold-start that finds no effect chosen on a channel leaves that channel alone.
fn run_hold_start(
    client: &mut Client,
    socket: Option<&Path>,
    effect: Option<String>,
    channel: Option<&str>,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let path = hold_path(socket)?;
    let _lock = lock_hold(&path)?;
    let chans = targets(client, channel)?;
    let mut file = read_hold(&path);
    let mut skipped = Vec::new();
    let mut plan = Vec::new();
    for c in &chans {
        let Some(held_effect) = effect.clone().or_else(|| c.effect.clone()) else {
            skipped.push(c.channel.clone());
            continue;
        };
        let still_held = file
            .channels
            .get(&c.channel)
            .is_some_and(|h| c.on && chosen_is(c, &h.held_effect));
        let held = if still_held {
            let mut h = file.channels[&c.channel].clone();
            h.held_effect = held_effect.clone();
            h
        } else {
            Held {
                was_on: c.on,
                was_effect: c.effect.clone(),
                was_custom: c.custom.clone(),
                was_amount: c.amount,
                was_params: c.params.clone(),
                held_effect: held_effect.clone(),
            }
        };
        plan.push((c.channel.clone(), held));
    }
    if plan.is_empty() {
        return Err(no_effect_error(&skipped, channel.is_some()));
    }
    // Write the memory first: a switch-on without a memory could never be undone.
    for (id, held) in &plan {
        file.channels.insert(id.clone(), held.clone());
    }
    write_hold(&path, &file)?;
    for (id, _) in &plan {
        if let Err(e) = send_set(
            client,
            Some(id),
            effect.clone(),
            None,
            BTreeMap::new(),
            Some(true),
        ) {
            // Nothing changed for this channel; do not keep a memory of a hold that never began.
            file.channels.remove(id);
            let _ = write_hold(&path, &file);
            return Err(e);
        }
    }
    let s = fetch_status(client, channel)?;
    print_status(out, json, &s)
}

/// Puts each held channel back as `hold-start` found it, including off.
fn run_hold_stop(
    client: &mut Client,
    socket: Option<&Path>,
    channel: Option<&str>,
    json: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    let path = hold_path(socket)?;
    let started = Instant::now();
    let (_lock, mut file, ids) = loop {
        let lock = lock_hold(&path)?;
        let file = read_hold(&path);
        let ids: Vec<String> = match channel {
            Some(c) => file.channels.keys().filter(|k| *k == c).cloned().collect(),
            None => file.channels.keys().cloned().collect(),
        };
        if !ids.is_empty() || started.elapsed() >= HOLD_GRACE {
            break (lock, file, ids);
        }
        drop(lock);
        std::thread::sleep(Duration::from_millis(10));
    };
    if ids.is_empty() {
        if json {
            json_line(
                out,
                &serde_json::json!({ "restored": [], "left_alone": [] }),
            )?;
        } else {
            writeln!(out, "No hold in progress. Nothing changed.")?;
        }
        return Ok(());
    }
    let now = fetch_status(client, None)?;
    let (mut restored, mut left_alone) = (Vec::new(), Vec::new());
    let mut failure = None;
    for id in ids {
        let held = file.channels[&id].clone();
        let current = now.channels.iter().find(|c| c.channel == id);
        // Only undo what the hold did. A channel that is gone, or that the person has since
        // switched off or changed, is left as it is.
        let ours = current.is_some_and(|c| c.on && chosen_is(c, &held.held_effect));
        if ours {
            let (effect, amount, params) = restore_parts(&held);
            match send_set(client, Some(&id), effect, amount, params, Some(held.was_on)) {
                Ok(_) => restored.push(id.clone()),
                Err(e) => {
                    // Keep the memory so that a second hold-stop can try again.
                    failure = Some(e);
                    continue;
                }
            }
        } else {
            left_alone.push(id.clone());
        }
        file.channels.remove(&id);
    }
    write_hold(&path, &file)?;
    if let Some(e) = failure {
        return Err(e);
    }
    if json {
        json_line(
            out,
            &serde_json::json!({
                "restored": restored,
                "left_alone": left_alone,
                "status": fetch_status(client, channel)?,
            }),
        )
    } else {
        let s = fetch_status(client, channel)?;
        for c in &left_alone {
            writeln!(out, "{c}: left alone, it was changed during the hold")?;
        }
        writeln!(out, "{}", status_text(&s))
    }
}

/// The request fields that bring a channel's effect back as it was.
fn restore_parts(h: &Held) -> (Option<String>, Option<f32>, BTreeMap<String, f32>) {
    match (h.was_effect.as_deref(), &h.was_custom) {
        (None, _) => (None, None, BTreeMap::new()),
        (Some("custom"), Some(saved)) => (Some(saved.clone()), None, BTreeMap::new()),
        // Your own values: "custom" keeps what is there, then the old values go back on top.
        (Some("custom"), None) => (Some("custom".into()), None, h.was_params.clone()),
        (Some(e), _) => (Some(e.to_owned()), Some(h.was_amount), BTreeMap::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(a: &[&str]) -> Result<VoiceFxCommand, String> {
        let mut g = GlobalFlags::default();
        parse_voice_fx_args(a.iter().map(|s| s.to_string()), &mut g)
    }

    #[test]
    fn parses_every_command() {
        use VoiceFxCommand as C;
        assert_eq!(parse(&[]).unwrap(), C::Status { channel: None });
        assert_eq!(
            parse(&["status", "--channel", "mic"]).unwrap(),
            C::Status {
                channel: Some("mic".into())
            }
        );
        assert_eq!(
            parse(&["--channel=mic"]).unwrap(),
            C::Status {
                channel: Some("mic".into())
            }
        );
        assert_eq!(parse(&["list"]).unwrap(), C::List);
        assert_eq!(
            parse(&[
                "set",
                "robot",
                "--amount",
                "70",
                "--keep-off",
                "--channel",
                "m"
            ])
            .unwrap(),
            C::Set {
                effect: "robot".into(),
                amount: Some(70.0),
                channel: Some("m".into()),
                keep_off: true
            }
        );
        assert_eq!(
            parse(&["on"]).unwrap(),
            C::On {
                effect: None,
                channel: None
            }
        );
        assert_eq!(
            parse(&["toggle", "giant"]).unwrap(),
            C::Toggle {
                effect: Some("giant".into()),
                channel: None
            }
        );
        assert_eq!(parse(&["off"]).unwrap(), C::Off { channel: None });
        assert_eq!(
            parse(&["amount", "35.5"]).unwrap(),
            C::Amount {
                amount: 35.5,
                channel: None
            }
        );
        assert_eq!(
            parse(&["hold-start", "robot"]).unwrap(),
            C::HoldStart {
                effect: Some("robot".into()),
                channel: None
            }
        );
        assert_eq!(
            parse(&["hold-stop"]).unwrap(),
            C::HoldStop { channel: None }
        );
        assert_eq!(
            parse(&["save", "mine", "--name", "My voice", "--overwrite"]).unwrap(),
            C::Save {
                id: "mine".into(),
                name: "My voice".into(),
                channel: None,
                overwrite: true
            }
        );
        assert_eq!(
            parse(&["delete", "mine"]).unwrap(),
            C::Delete { id: "mine".into() }
        );
        assert_eq!(parse(&["retry"]).unwrap(), C::Retry);
        assert_eq!(parse(&["--help"]).unwrap(), C::Help);
    }

    #[test]
    fn refuses_what_does_not_fit() {
        assert!(parse(&["set"]).unwrap_err().contains("needs an effect"));
        assert!(parse(&["amount", "101"]).unwrap_err().contains("0 to 100"));
        assert!(parse(&["amount", "-5"]).is_err());
        assert!(parse(&["amount", "loud"]).is_err());
        assert!(parse(&["set", "robot", "--amount", "nan"]).is_err());
        assert!(parse(&["save", "mine"]).unwrap_err().contains("--name"));
        assert!(parse(&["off", "robot"]).unwrap_err().contains("too many"));
        assert!(
            parse(&["on", "--keep-off"])
                .unwrap_err()
                .contains("Unknown option")
        );
        assert!(parse(&["hold-stop", "--channel"]).is_err());
        assert!(
            parse(&["frobnicate"])
                .unwrap_err()
                .contains("Unknown voice-fx")
        );
    }

    #[test]
    fn restore_brings_back_what_was_there() {
        let mut h = Held {
            was_on: false,
            was_effect: Some("robot".into()),
            was_custom: None,
            was_amount: 30.0,
            was_params: BTreeMap::new(),
            held_effect: "giant".into(),
        };
        assert_eq!(
            restore_parts(&h),
            (Some("robot".into()), Some(30.0), BTreeMap::new())
        );
        h.was_effect = None;
        assert_eq!(restore_parts(&h), (None, None, BTreeMap::new()));
        h.was_effect = Some("custom".into());
        h.was_params = BTreeMap::from([("voice-fx.pitch".to_owned(), -3.0)]);
        assert_eq!(restore_parts(&h).0.as_deref(), Some("custom"));
        assert_eq!(restore_parts(&h).2.len(), 1);
        h.was_custom = Some("mine".into());
        assert_eq!(restore_parts(&h).0.as_deref(), Some("mine"));
    }
}
