//! `norse-voice-ctl`: command-line client for the Norse Voice service (D3).
//!
//! It holds no device logic. Every safety rule lives in the service; this program only asks.

mod args;
mod soundboard;
mod studio;
mod update;
mod voice_fx;
mod voice_fx_apply;

use args::{Command, choice_list, format_value, parse_args, parse_value};
use nv_core::Value;
use nv_ipc::{Client, DeviceSummary, Event, ParamState, Request, Response};
use serde::Serialize;
use soundboard::{SOUNDBOARD_HELP, SoundboardCommand, format_soundboard_event, run_soundboard};
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use studio::{STUDIO_HELP, StudioCommand, format_studio_event, run_studio};
use voice_fx::{
    VOICE_FX_HELP, VoiceFxCommand, format_voice_fx_event, run_voice_fx, without_voice_fx,
};

const HELP: &str = "\
norse-voice-ctl: control USB microphones through the Norse Voice service

Usage: norse-voice-ctl [--json] [--socket <path>] <command>

Commands:
  devices                         List connected devices
  state <device>                  Show every setting of a device
  get <device> <param>            Print one setting's value
  set <device> <param> <value>    Change a setting (on/off, a number, or a choice name or number)
  profiles                        List saved profiles
  apply <device> <profile>        Apply a saved profile to a device
  save <device> <name>            Save the device's current settings as a profile
  default <device> <profile>      Make this the model's default profile (applied by itself to simulated
                                  devices only; on a real device, use 'apply')
  default <device> --none         No default profile for this model
  delete <profile>                Delete a saved profile (the file on this computer)
  kept <device>                   Show the settings Norse Voice keeps for a microphone that forgets
                                  them when unplugged (NT-USB+), and any conflict
  resolve-settings <device> use-mine|keep-microphone
                                  In a conflict: put your Norse Voice settings back, or keep what is
                                  on the microphone and use that from now on
  watch                           Print changes as they happen (stop with Ctrl+C)
  voice-mix [status|on|off]       Show or switch \"Make the mix available to other programs\": the
                                  studio mix as the microphone \"Norse Voice Mix\" for OBS, Discord
                                  or Audacity (the microphone stays in use while it is on)
  voice-fx <subcommand>           Voice effects: status, list, set, on, off, toggle, amount, hold-start,
                                  hold-stop, save, delete, retry (see 'voice-fx --help')
  update check                    Ask GitHub whether there is a newer version (one request, without
                                  anything about you or this computer)
  update install                  Download the new version's package, check its signature and install
                                  it with the system's package manager (asks for the password)
  studio <subcommand>             Control the Recording Studio (see 'studio --help')
  soundboard <subcommand>         Control the Soundboard (see 'soundboard --help')

Studio commands:
  studio status                   Show recorder state, position, loudness, and pending requests
  studio record [--source <id>] [--title <name>] [--count-in <ms>]
                                  Request to start recording (confirmed in app)
  studio pause                    Pause the active recording
  studio resume [--mode here|pick-up] [--preroll <secs>]
                                  Request to resume a paused recording (confirmed in app)
  studio stop                     Stop the active recording cleanly
  studio marker [--label <text>] [--at-ms <ms> [--edited]]
                                  Add a marker at the current position or at <ms>
  studio retake [--line <id>]     Mark a retake on the active teleprompter line
  studio cut <take> <from> <to> [--edited] [--why <reason>]
                                  Cut a range from a take (seconds, mm:ss.mmm, or hh:mm:ss.mmm)
  studio auto-pause [--tx-dropout on|off] [--silence <secs>|off] [--script-end on|off]
                                  Show or change when recording pauses by itself
  studio rename <take> <name>     Give a stopped take a new name (the folder keeps its name)
  studio hit list|remove|restore|undo <take> [<n>...]
                                  List soundboard hits, or take them out of the mix and back
  studio apply-effect <take> <effect> [--amount <0-100>] [--track <name>]... [--wait]
                                  Apply a voice effect to a finished take, as a new version made
                                  from the raw tracks ('off' as the effect goes back)
  studio chapters <take>          List the chapters in play order, with every reading of each
  studio retake-chapter <take> <chapter> [--count-in <ms>]
                                  Request to read one chapter again (confirmed in app)
  studio use-reading <take> <chapter> <reading>
                                  Hear another reading of a chapter (undoable)
  studio split-at <take> <time>   Set a split point on every track (undoable)
  studio clean-gaps <take> [--pause <ms>] [--preview]
                                  Replace breaths and clicks between prompter lines with a pause
  studio undo <take> [--agent]    Undo the latest edit step on a take
  studio history <take>           Show the edit history of a take
  studio export-presets           List available export presets
  studio export <take> <out-dir-or-file> [--preset <id>] [--what mix|tracks|parts|lines] [--wait] [--raw|--enhanced]
                                  Export a take (Edited by default; --raw is Original, --enhanced adds Enhance)

Soundboard commands:
  soundboard list [--bank <id|index>]
                                  List soundboard banks, pads, loudness, and status
  soundboard play <slot|pad-id> [--bank <id|index>] [--cue]
                                  Trigger a pad (1-based slot or pad id; --cue plays to headphones only)
  soundboard stop <slot|pad-id> [--bank <id|index>] [--fade-ms <ms>]
                                  Stop one playing pad with optional fade-out
  soundboard stop-all [--fade-ms <ms>]
                                  Stop all playing soundboard pads
  soundboard level [--gain-db <db>] [--mute on|off] [--duck on|off] [--cue on|off] [--virtual on|off]
                                  Show or update soundboard bus gain, mute, ducking, cue, and virtual source
  soundboard bank [<n|next|prev|id>]
                                  Show banks and active bank (or check active bank)
  soundboard retry                Switch the soundboard back on after it was turned off
  soundboard import <file|folder> [--bank <id|index>] [--new-banks] [--link] [--max-files <n>]
                                  [--license <text>] [--author <text>] [--source-url <url>] [--tag <tag>]...
                                  Add one sound, or every audio file in a folder, onto free pads
  soundboard export-bank <bank> <folder>
                                  Write a bank as a folder (bank.toml and clips/)
  soundboard import-bank <folder>
                                  Add a bank folder made by export-bank as a new bank
  soundboard library [--query <text>] [--tag <tag>]
                                  List the clips with license, author, source, and tags
  soundboard clip-info <sha256> [--license <text>] [--author <text>] [--source-url <url>] [--tags <a,b,c>]
                                  Set the info of a clip (a single - clears a field)
  soundboard put <sha256> [--bank <id|index>] [--slot <1-16>]
                                  Put a sound from the clip library on an empty pad
  soundboard credits [--bank <id|index>]
                                  Print the credit text for the CC BY sounds on the board
  soundboard recipes              List the recipes of 'Generate a sound'
  soundboard generate <recipe> [--length <ms>] [--pitch <semitones>] [--brightness <0-100>]
                      [--bank <id|index>] [--slot <1-16>] [--library-only] [--preview]
                                  Make a sound by code (censor-beep, ding, swoosh, ...) into the
                                  library and onto an empty pad; --preview only plays it

Options:
  --json         Machine-readable output (one JSON value per line)
  --socket <path>  Talk to the service on this socket instead of
                   $XDG_RUNTIME_DIR/norse-voice/daemon.sock
  -h, --help     Show this help
  -V, --version  Show the version

The Norse Voice service (norse-voiced) must be running. Device ids come from 'devices'
('default' also takes a model key such as podmic-usb). Profiles are files on this computer;
nothing is ever stored on the microphone.
";

/// Exit code 1: the request failed. Exit code 2: the command line was wrong.
fn main() -> ExitCode {
    let cli = match parse_args(std::env::args().skip(1)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("norse-voice-ctl: {e}");
            return ExitCode::from(2);
        }
    };
    let socket = cli.socket.clone();
    match run(cli.command, cli.json, socket.as_deref()) {
        Ok(()) => ExitCode::SUCCESS,
        // A closed pipe (for example `... | head`) is not an error worth shouting about.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("norse-voice-ctl: {}", explain(&e, socket.as_deref()));
            ExitCode::FAILURE
        }
    }
}

/// Turns an I/O error into what happened, why, and what to do next.
fn explain(e: &io::Error, socket: Option<&Path>) -> String {
    match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            let place = socket
                .map(Path::to_path_buf)
                .or_else(nv_ipc::socket_path)
                .map(|p| format!(" (looked for {})", p.display()))
                .unwrap_or_else(|| {
                    " (XDG_RUNTIME_DIR is not set, so there is no socket folder)".into()
                });
            format!(
                "Can't reach the Norse Voice service{place}. It is probably not running. \
                 Start it with 'systemctl --user start norse-voiced', or run 'norse-voiced' in a terminal."
            )
        }
        io::ErrorKind::PermissionDenied => "The service socket is not accessible to this user. \
             Run this program as the same user that runs norse-voiced."
            .into(),
        io::ErrorKind::UnexpectedEof => {
            "The service closed the connection. It may have stopped or restarted; \
             check 'systemctl --user status norse-voiced' and try again."
                .into()
        }
        _ => e.to_string(),
    }
}

fn run(command: Command, json: bool, socket: Option<&Path>) -> io::Result<()> {
    match command {
        Command::Help => {
            print!("{}", help_for(HELP, socket));
            return Ok(());
        }
        Command::Studio(StudioCommand::Help) => {
            print!("{}", help_for(STUDIO_HELP, socket));
            return Ok(());
        }
        Command::Soundboard(SoundboardCommand::Help) => {
            print!("{SOUNDBOARD_HELP}");
            return Ok(());
        }
        Command::VoiceFx(VoiceFxCommand::Help) => {
            if !experimental(socket).voice_fx {
                return Err(io::Error::other(nv_ipc::VOICE_FX_OFF));
            }
            print!("{VOICE_FX_HELP}");
            return Ok(());
        }
        Command::Version => {
            println!("norse-voice-ctl {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Command::Watch => return watch(json, socket),
        Command::Update { install } => return update::run(install, json, socket),
        _ => {}
    }
    let mut client = connect(socket)?;
    let mut out = io::stdout().lock();
    match command {
        Command::Devices => match client.call(&Request::Devices)? {
            Response::Devices { devices } => {
                if json {
                    json_line(&mut out, &devices)?;
                } else if devices.is_empty() {
                    writeln!(out, "No devices found. Plug in a supported microphone.")?;
                } else {
                    for d in &devices {
                        writeln!(out, "{}", device_line(d))?;
                    }
                }
                Ok(())
            }
            other => unexpected(other),
        },
        Command::State { device } => {
            let (summary, params) = fetch_state(&mut client, &device)?;
            if json {
                json_line(
                    &mut out,
                    &serde_json::json!({ "device": summary, "params": params }),
                )?;
            } else {
                writeln!(out, "{}", device_line(&summary))?;
                for p in &params {
                    writeln!(out, "  {}", param_line(p))?;
                }
            }
            Ok(())
        }
        Command::Get { device, param } => {
            let (_, params) = fetch_state(&mut client, &device)?;
            let p = find_param(&params, &device, &param)?;
            let Some(value) = &p.value else {
                return Err(io::Error::other(format!(
                    "Can't read '{param}': it is {} on this device. \
                     Only verified settings can be read. See 'state {device}' for what can.",
                    word(&p.verification)
                )));
            };
            if json {
                json_line(
                    &mut out,
                    &serde_json::json!({ "device": device, "param": param, "value": value }),
                )?;
            } else {
                writeln!(out, "{}", format_value(value, Some(p)))?;
            }
            Ok(())
        }
        Command::Set {
            device,
            param,
            value,
        } => {
            let (_, params) = fetch_state(&mut client, &device)?;
            let p = find_param(&params, &device, &param)?;
            let v = parse_value(&value, p).map_err(io::Error::other)?;
            if !p.writable
                && p.capability == nv_core::Capability::Mute
                && p.verification == nv_core::Verification::ReadVerified
            {
                return Err(io::Error::other(format!(
                    "Can't change '{param}': this microphone is muted and unmuted only with its \
                     own control (the PodMic USB's wheel). Norse Voice shows it and never \
                     changes it."
                )));
            }
            if !p.writable {
                return Err(io::Error::other(format!(
                    "Can't change '{param}': it is {} on this device. \
                     Only settings we have verified are writable. See 'state {device}' for what can be changed.",
                    word(&p.verification)
                )));
            }
            match client.call(&Request::Set {
                device: device.clone(),
                param: param.clone(),
                value: v,
            })? {
                Response::Set { value } => {
                    if json {
                        json_line(
                            &mut out,
                            &serde_json::json!({ "device": device, "param": param, "value": value }),
                        )?;
                    } else {
                        writeln!(
                            out,
                            "{param} = {} (read back from the device)",
                            format_value(&value, Some(p))
                        )?;
                    }
                    Ok(())
                }
                other => unexpected(other),
            }
        }
        Command::Profiles => match client.call(&Request::Profiles)? {
            Response::Profiles { profiles } => {
                if json {
                    json_line(&mut out, &profiles)?;
                } else if profiles.is_empty() {
                    writeln!(
                        out,
                        "No saved profiles. Create one with 'save <device> <name>'."
                    )?;
                } else {
                    for p in &profiles {
                        let default = if p.default { ", default" } else { "" };
                        writeln!(out, "{}  (for {}{default})", p.name, p.device)?;
                    }
                }
                Ok(())
            }
            other => unexpected(other),
        },
        Command::Apply { device, profile } => {
            match client.call(&Request::ApplyProfile {
                device,
                name: profile.clone(),
            })? {
                Response::Applied { applied, skipped } => {
                    if json {
                        json_line(
                            &mut out,
                            &serde_json::json!({ "applied": applied, "skipped": skipped }),
                        )?;
                    } else {
                        writeln!(
                            out,
                            "Applied '{profile}': {applied} {} now as in the profile, {} skipped.",
                            if applied == 1 {
                                "setting is"
                            } else {
                                "settings are"
                            },
                            skipped.len()
                        )?;
                        for (param, why) in &skipped {
                            writeln!(out, "  Skipped {param}: {why}")?;
                        }
                        if !skipped.is_empty() {
                            writeln!(
                                out,
                                "The profile was only partly applied, so the device shows it as edited."
                            )?;
                        }
                    }
                    Ok(())
                }
                other => unexpected(other),
            }
        }
        Command::Default { device, profile } => {
            // A device id gives its model; anything else is taken as a model key, which the
            // service checks.
            let model = match client.call(&Request::Devices)? {
                Response::Devices { devices } => devices
                    .into_iter()
                    .find(|d| d.id == device)
                    .map_or(device, |d| d.model),
                other => return unexpected(other),
            };
            match client.call(&Request::SetDefaultProfile {
                model,
                name: profile,
            })? {
                Response::DefaultSet { model, name } => {
                    if json {
                        json_line(
                            &mut out,
                            &serde_json::json!({ "model": model, "default": name }),
                        )?;
                    } else {
                        match name {
                            Some(name) => writeln!(
                                out,
                                "'{name}' is now the default profile for {model}. It is applied by \
                                 itself to simulated devices only; apply it to a real device yourself."
                            )?,
                            None => writeln!(out, "No default profile for {model}.")?,
                        }
                    }
                    Ok(())
                }
                other => unexpected(other),
            }
        }
        Command::Delete { profile } => {
            match client.call(&Request::DeleteProfile { name: profile })? {
                Response::Deleted { name } => {
                    if json {
                        json_line(&mut out, &serde_json::json!({ "deleted": name }))?;
                    } else {
                        writeln!(out, "Deleted profile '{name}' from this computer.")?;
                    }
                    Ok(())
                }
                other => unexpected(other),
            }
        }
        Command::Save { device, name } => {
            match client.call(&Request::SaveProfile {
                device,
                name,
                create_only: false,
            })? {
                Response::Saved { name } => {
                    if json {
                        json_line(&mut out, &serde_json::json!({ "saved": name }))?;
                    } else {
                        writeln!(
                            out,
                            "Saved profile '{name}' (on this computer, not on the microphone)."
                        )?;
                    }
                    Ok(())
                }
                other => unexpected(other),
            }
        }
        Command::Kept { device } => {
            let summary = match client.call(&Request::Devices)? {
                Response::Devices { devices } => devices
                    .into_iter()
                    .find(|d| d.id == device)
                    .ok_or_else(|| {
                        io::Error::other(format!(
                            "No device called '{device}' is connected. See 'devices' for the ids."
                        ))
                    })?,
                other => return unexpected(other),
            };
            if json {
                json_line(
                    &mut out,
                    &serde_json::json!({ "device": summary.id, "kept": summary.kept }),
                )?;
            } else {
                match &summary.kept {
                    Some(k) => write_kept(&mut out, &summary.id, k)?,
                    None => writeln!(
                        out,
                        "Norse Voice keeps no settings for {}: it keeps its own, or it has not \
                         connected as a controllable device yet.",
                        summary.name
                    )?,
                }
            }
            Ok(())
        }
        Command::Resolve { device, choice } => {
            match client.call(&Request::ResolveSettings { device, choice })? {
                Response::SettingsResolved { device } => {
                    if json {
                        json_line(&mut out, &device)?;
                    } else if let Some(k) = &device.kept {
                        writeln!(out, "{}", k.message)?;
                    }
                    Ok(())
                }
                other => unexpected(other),
            }
        }
        Command::VoiceMix { on } => {
            let req = match on {
                Some(on) => Request::VoiceMixSet { on },
                None => Request::VoiceMixStatus,
            };
            match client.call(&req)? {
                Response::VoiceMix { status } => {
                    if json {
                        json_line(&mut out, &status)?;
                    } else {
                        writeln!(out, "{}", voice_mix_text(&status))?;
                    }
                    Ok(())
                }
                other => unexpected(other),
            }
        }
        Command::VoiceFx(cmd) => run_voice_fx(cmd, &mut client, socket, json, &mut out),
        Command::Studio(cmd) => run_studio(cmd, &mut client, json, &mut out),
        Command::Soundboard(cmd) => run_soundboard(cmd, &mut client, json, &mut out),
        Command::Help | Command::Version | Command::Watch | Command::Update { .. } => {
            unreachable!("handled above")
        }
    }
}

/// What `voice-mix` says about the Norse Voice Mix source.
fn voice_mix_text(s: &nv_ipc::VoiceMixStatus) -> String {
    if !s.on {
        return "Norse Voice Mix is off. Turn it on with 'norse-voice-ctl voice-mix on'.".into();
    }
    if let Some(e) = &s.error {
        return format!("Norse Voice Mix is switched on, but: {e}");
    }
    if !s.active {
        return "Norse Voice Mix is switched on and starting.".into();
    }
    let mics = if s.devices.is_empty() {
        "no microphone is connected, so it gives silence".to_owned()
    } else {
        format!("microphones in it: {}", s.devices.join(", "))
    };
    format!(
        "Norse Voice Mix is on: choose it as the microphone in OBS, Discord or Audacity ({mics}). \
         The microphone is in use while it is on."
    )
}

/// Subscribes on its own connection and prints one line per event until the service goes away.
fn watch(json: bool, socket: Option<&Path>) -> io::Result<()> {
    let mut events = connect(socket)?.into_events()?;
    // A second connection looks up choice names, only when an event needs one.
    let mut names = Names::new(socket);
    let mut out = io::stdout().lock();
    while let Some(event) = events.next_event()? {
        names.update(&event);
        if json {
            json_line(&mut out, &event)?;
        } else {
            writeln!(out, "{}", event_line(&event, &mut names))?;
        }
        out.flush()?;
    }
    Err(io::ErrorKind::UnexpectedEof.into())
}

/// Connects to the given socket, or the standard one.
/// What the running service has switched on (D17.58). Nothing when it does not run or does not say.
fn experimental(socket: Option<&Path>) -> nv_ipc::Experimental {
    connect(socket).map_or_else(|_| Default::default(), |c| c.experimental())
}

/// The help text, with the voice effect commands only when the service has them switched on.
fn help_for(help: &str, socket: Option<&Path>) -> String {
    if experimental(socket).voice_fx {
        help.to_owned()
    } else {
        without_voice_fx(help)
    }
}

fn connect(socket: Option<&Path>) -> io::Result<Client> {
    match socket {
        Some(path) => Client::connect_to(path, "cli"),
        None => Client::connect("cli"),
    }
}

/// Parameter descriptions per device, fetched on demand for `watch` so a choice can be shown by
/// name. A device that is added, removed or changed is forgotten and fetched again when needed.
struct Names {
    socket: Option<std::path::PathBuf>,
    client: Option<Client>,
    params: HashMap<String, Vec<ParamState>>,
}

impl Names {
    fn new(socket: Option<&Path>) -> Names {
        Names {
            socket: socket.map(Path::to_path_buf),
            client: None,
            params: HashMap::new(),
        }
    }

    fn update(&mut self, event: &Event) {
        match event {
            Event::DeviceAdded { device } | Event::AllowedChanged { device } => {
                self.params.remove(&device.id);
            }
            Event::DeviceRemoved { id } => {
                self.params.remove(id);
            }
            _ => {}
        }
    }

    /// The description of `param` on `device`, when the service can tell.
    fn param(&mut self, device: &str, param: &str) -> Option<&ParamState> {
        if !self.params.contains_key(device) {
            if self.client.is_none() {
                self.client = connect(self.socket.as_deref()).ok();
            }
            let client = self.client.as_mut()?;
            match fetch_state(client, device) {
                Ok((_, params)) => {
                    self.params.insert(device.to_owned(), params);
                }
                Err(_) => {
                    self.client = None; // reconnect next time
                    return None;
                }
            }
        }
        self.params.get(device)?.iter().find(|p| p.id == param)
    }
}

fn event_line(e: &Event, names: &mut Names) -> String {
    match e {
        Event::DeviceAdded { device } => format!("Device added: {}", device_line(device)),
        Event::DeviceRemoved { id } => format!("Device removed: {id}"),
        Event::ParamChanged {
            device,
            param,
            value,
        } => {
            let shown = match value {
                Value::Choice(_) => format_value(value, names.param(device, param)),
                _ => value.to_string(),
            };
            format!("{device}: {param} = {shown}")
        }
        Event::ParamAbsent {
            device,
            param,
            reason,
        } => format!("{device}: {param} unavailable: {reason}"),
        Event::AllowedChanged { device } => format!("{}: available features changed", device.id),
        Event::ProfilesChanged => "Profiles changed".into(),
        Event::DeviceChanged { device } => format!("Device changed: {}", device_line(device)),
        Event::SettingsConflict {
            device,
            differences,
        } => format!(
            "{device}: the microphone was changed elsewhere ({}); nothing was written. Choose \
             with 'resolve-settings {device} use-mine' or '... keep-microphone'",
            differences
                .iter()
                .map(difference_text)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Event::AudioChanged { status } => format!(
            "Audio engine: {}{}",
            if status.running { "running" } else { "stopped" },
            status
                .reason
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default()
        ),
        // Meter lines only come on a meter stream, never on `watch`.
        Event::Meter { device, .. } => format!("{device}: meter reading"),
        other => format_soundboard_event(other)
            .or_else(|| format_voice_fx_event(other))
            .or_else(|| format_studio_event(other))
            .unwrap_or_else(|| "Studio event".into()),
    }
}

fn fetch_state(client: &mut Client, device: &str) -> io::Result<(DeviceSummary, Vec<ParamState>)> {
    match client.call(&Request::State {
        device: device.into(),
    })? {
        Response::State { device, params } => Ok((device, params)),
        other => unexpected(other),
    }
}

fn find_param<'a>(
    params: &'a [ParamState],
    device: &str,
    param: &str,
) -> io::Result<&'a ParamState> {
    params.iter().find(|p| p.id == param).ok_or_else(|| {
        io::Error::other(format!(
            "Device '{device}' has no setting called '{param}'. See the available settings with 'state {device}'."
        ))
    })
}

/// A service error becomes the error message; anything else is a protocol mismatch.
fn unexpected<T>(r: Response) -> io::Result<T> {
    match r {
        Response::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::other(format!(
            "The service sent an answer this program does not expect ({other:?}). Update norse-voice-ctl and norse-voiced together."
        ))),
    }
}

fn json_line(out: &mut impl Write, v: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, v).map_err(io::Error::other)?;
    writeln!(out)
}

/// The kebab-case name used on the wire, for a plain enum.
fn word(v: &impl Serialize) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

/// One difference of a settings conflict, for people.
fn difference_text(d: &nv_ipc::KeptDifference) -> String {
    let show = |v: &Value| match v {
        Value::Choice(i) => d
            .choices
            .get(usize::from(*i))
            .cloned()
            .unwrap_or_else(|| v.to_string()),
        other => other.to_string(),
    };
    format!(
        "{}: yours {}, on the microphone {}",
        d.label,
        show(&d.mine),
        show(&d.on_device)
    )
}

/// The kept-settings status of a device, for people.
fn write_kept(out: &mut impl Write, id: &str, k: &nv_ipc::KeptStatus) -> io::Result<()> {
    writeln!(out, "{}", k.message)?;
    for d in &k.differences {
        writeln!(out, "  {}", difference_text(d))?;
    }
    if k.state == nv_ipc::KeptState::Conflict {
        writeln!(
            out,
            "Choose: 'norse-voice-ctl resolve-settings {id} use-mine' (put your settings back) \
             or 'norse-voice-ctl resolve-settings {id} keep-microphone' (keep what is on it)."
        )?;
    }
    Ok(())
}

fn device_line(d: &DeviceSummary) -> String {
    let mut s = format!("{}  {}", d.id, d.name);
    if let Some(fw) = &d.firmware {
        s.push_str(&format!("  firmware {fw}"));
    }
    if d.simulated {
        s.push_str("  [simulated]");
    }
    if !d.controllable {
        s.push_str("  [detected, not controllable]");
    }
    if let Some(profile) = &d.profile {
        s.push_str(&format!("  profile '{profile}'"));
        if d.edited {
            s.push_str(" (edited)");
        }
    }
    if let Some(reason) = d.reason.as_ref().filter(|_| !d.controllable) {
        s.push_str(&format!("\n    {reason}"));
    }
    if let Some(k) = &d.kept {
        s.push_str(&format!("\n    {}", k.message));
        if k.state == nv_ipc::KeptState::Conflict {
            s.push_str(&format!(" See 'kept {}'.", d.id));
        }
    }
    s
}

fn param_line(p: &ParamState) -> String {
    let value = match &p.value {
        Some(v) => format_value(v, Some(p)),
        None => "unknown".into(),
    };
    let mut s = format!(
        "{} = {value}  ({}, {})",
        p.id,
        word(&p.verification),
        if p.writable { "writable" } else { "read-only" }
    );
    if !p.choices.is_empty() {
        s.push_str(&format!("  choices: {}", choice_list(p)));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_ipc::{LoopbackResult, LoopbackState, SoundboardBank, SoundboardStatus};

    #[test]
    fn voice_mix_text_says_where_to_pick_it_and_why_not() {
        assert!(HELP.contains("voice-mix [status|on|off]"));
        let mut st = nv_ipc::VoiceMixStatus::default();
        assert!(voice_mix_text(&st).contains("is off"));
        st.on = true;
        st.active = true;
        st.devices = vec!["sim-podmic-usb".into()];
        let t = voice_mix_text(&st);
        assert!(
            t.contains("OBS, Discord or Audacity") && t.contains("sim-podmic-usb"),
            "{t}"
        );
        assert!(t.contains("in use"), "{t}");
        st.devices.clear();
        assert!(voice_mix_text(&st).contains("silence"));
        st.error = Some("the audio engine is off".into());
        assert!(voice_mix_text(&st).contains("the audio engine is off"));
    }

    #[test]
    fn help_lists_soundboard_commands_and_event_line_formats_soundboard_and_loopback() {
        assert!(HELP.contains("soundboard <subcommand>"));
        assert!(HELP.contains("soundboard list"));
        assert!(HELP.contains("soundboard play"));
        assert!(HELP.contains("soundboard stop-all"));
        assert!(HELP.contains("soundboard level"));
        assert!(HELP.contains("soundboard bank"));

        // Without voice effects (D17.58) only their entries are gone, with their extra lines.
        for help in [HELP, STUDIO_HELP] {
            let short = without_voice_fx(help);
            let low = short.to_lowercase();
            assert!(help.contains("apply-effect"));
            for word in ["voice-fx", "effect", "hold-start"] {
                assert!(!low.contains(word), "{word}: {short}");
            }
            assert!(short.contains("chapters <take>") && short.contains("hit "));
            let left: Vec<&str> = short.lines().collect();
            assert!(help.lines().filter(|l| left.contains(l)).count() == left.len());
        }
        assert!(without_voice_fx(HELP).contains("voice-mix [status|on|off]"));

        let mut names = Names::new(None);
        let sb_state = Event::SoundboardState {
            status: Box::new(SoundboardStatus {
                available: true,
                gain_db: -2.0,
                ..SoundboardStatus::default()
            }),
        };
        let s1 = event_line(&sb_state, &mut names);
        assert!(s1.contains("Soundboard: idle"), "{s1}");

        let sb_changed = Event::SoundboardChanged {
            banks: vec![SoundboardBank {
                id: "default".into(),
                name: "Default".into(),
                index: 0,
                pads: vec![],
            }],
            status: Box::new(SoundboardStatus::default()),
        };
        let s2 = event_line(&sb_changed, &mut names);
        assert_eq!(s2, "Soundboard changed: 1 bank, 0 pads, 0 active");

        let loopback = Event::LoopbackResult {
            device: "sim-podmic-usb".into(),
            state: LoopbackState::Completed,
            result: Some(Box::new(LoopbackResult {
                latency_samples: 937.0,
                latency_ms: 19.52,
                sample_rate: 48_000,
                snr_db: 22.0,
                peak_snr_db: 30.0,
                confidence: 0.99,
                actual_quantum: Some(256),
                warnings: vec![],
            })),
            error: None,
        };
        let s3 = event_line(&loopback, &mut names);
        assert!(
            s3.contains("Studio loopback sim-podmic-usb: 19.52 ms"),
            "{s3}"
        );
    }
}
