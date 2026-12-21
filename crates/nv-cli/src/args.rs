//! Hand-written argument and value parsing.

use crate::soundboard::{SoundboardCommand, parse_soundboard_args};
use crate::studio::{StudioCommand, parse_studio_args};
use crate::voice_fx::{VoiceFxCommand, parse_voice_fx_args};
use nv_core::{ParamKind, Value};
use nv_ipc::ParamState;
use std::path::PathBuf;

/// What the user asked for.
#[derive(Debug, PartialEq)]
pub enum Command {
    Devices,
    State {
        device: String,
    },
    Get {
        device: String,
        param: String,
    },
    Set {
        device: String,
        param: String,
        value: String,
    },
    Profiles,
    Apply {
        device: String,
        profile: String,
    },
    Save {
        device: String,
        name: String,
    },
    /// Set (`Some`) or clear (`None`) the default profile of a device's model.
    Default {
        device: String,
        profile: Option<String>,
    },
    Delete {
        profile: String,
    },
    /// What the service did with the settings it keeps for a device that forgets them (D17.50).
    Kept {
        device: String,
    },
    /// The person's choice in a settings conflict.
    Resolve {
        device: String,
        choice: nv_ipc::KeptChoice,
    },
    Watch,
    /// Show (`None`) or switch "Make the mix available to other programs" (D17.54).
    VoiceMix {
        on: Option<bool>,
    },
    /// Voice effects (D17.56).
    VoiceFx(VoiceFxCommand),
    Studio(StudioCommand),
    Soundboard(SoundboardCommand),
    /// Ask GitHub for a newer version (`false`), or install it (`true`) (D17.59).
    Update {
        install: bool,
    },
    Help,
    Version,
}

/// Global flags parsed across top-level and `studio` subcommands.
#[derive(Debug, Default)]
pub struct GlobalFlags {
    pub json: bool,
    pub help: bool,
    pub version: bool,
    pub socket: Option<PathBuf>,
}

/// Consumes one global flag (`--json`, `--socket`, `-h`/`--help`, `-V`/`--version`).
/// Returns `Ok(true)` if `token` was a global flag, `Ok(false)` otherwise.
pub fn parse_global_flag<I: Iterator<Item = String>>(
    token: &str,
    args: &mut I,
    globals: &mut GlobalFlags,
) -> Result<bool, String> {
    match token {
        "--json" => {
            globals.json = true;
            Ok(true)
        }
        "--socket" => {
            let Some(path) = args.next().filter(|p| !p.is_empty()) else {
                return Err(
                    "'--socket' needs a path, for example '--socket /path/to/daemon.sock'.".into(),
                );
            };
            globals.socket = Some(PathBuf::from(path));
            Ok(true)
        }
        s if s.starts_with("--socket=") => {
            let path = &s["--socket=".len()..];
            if path.is_empty() {
                return Err("'--socket=' needs a path after the equals sign.".into());
            }
            globals.socket = Some(PathBuf::from(path));
            Ok(true)
        }
        "--help" | "-h" => {
            globals.help = true;
            Ok(true)
        }
        "--version" | "-V" => {
            globals.version = true;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// A parsed command line.
#[derive(Debug, PartialEq)]
pub struct Cli {
    pub json: bool,
    /// `--socket <path>`: talk to the service on this socket instead of the standard one.
    pub socket: Option<PathBuf>,
    pub command: Command,
}

/// Parses the arguments after the program name. The error is a plain-English message.
pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Cli, String> {
    let mut globals = GlobalFlags::default();
    let mut pos: Vec<String> = Vec::new();
    let mut args = args.into_iter();
    while let Some(a) = args.next() {
        if parse_global_flag(&a, &mut args, &mut globals)? {
            continue;
        }
        match a.as_str() {
            // Only meaningful as the last argument of `default`; checked below.
            "--none" => pos.push(a),
            s if s.starts_with("--") => {
                return Err(format!(
                    "Unknown option '{s}'. Run 'norse-voice-ctl --help' to see the options."
                ));
            }
            "studio" if pos.is_empty() => {
                if globals.version {
                    return Ok(Cli {
                        json: globals.json,
                        socket: globals.socket,
                        command: Command::Version,
                    });
                }
                if globals.help {
                    return Ok(Cli {
                        json: globals.json,
                        socket: globals.socket,
                        command: Command::Studio(StudioCommand::Help),
                    });
                }
                let studio_cmd = parse_studio_args(args, &mut globals)?;
                if globals.version {
                    return Ok(Cli {
                        json: globals.json,
                        socket: globals.socket,
                        command: Command::Version,
                    });
                }
                return Ok(Cli {
                    json: globals.json,
                    socket: globals.socket,
                    command: Command::Studio(studio_cmd),
                });
            }
            "soundboard" if pos.is_empty() => {
                if globals.version {
                    return Ok(Cli {
                        json: globals.json,
                        socket: globals.socket,
                        command: Command::Version,
                    });
                }
                if globals.help {
                    return Ok(Cli {
                        json: globals.json,
                        socket: globals.socket,
                        command: Command::Soundboard(SoundboardCommand::Help),
                    });
                }
                let sb_cmd = parse_soundboard_args(args, &mut globals)?;
                if globals.version {
                    return Ok(Cli {
                        json: globals.json,
                        socket: globals.socket,
                        command: Command::Version,
                    });
                }
                return Ok(Cli {
                    json: globals.json,
                    socket: globals.socket,
                    command: Command::Soundboard(sb_cmd),
                });
            }
            "voice-fx" if pos.is_empty() => {
                let command = Command::VoiceFx(parse_voice_fx_args(args, &mut globals)?);
                let command = if globals.version {
                    Command::Version
                } else {
                    command
                };
                return Ok(Cli {
                    json: globals.json,
                    socket: globals.socket,
                    command,
                });
            }
            _ => pos.push(a),
        }
    }
    if globals.help {
        return Ok(Cli {
            json: globals.json,
            socket: globals.socket,
            command: Command::Help,
        });
    }
    if globals.version {
        return Ok(Cli {
            json: globals.json,
            socket: globals.socket,
            command: Command::Version,
        });
    }
    let mut it = pos.into_iter();
    let Some(name) = it.next() else {
        return Ok(Cli {
            json: globals.json,
            socket: globals.socket,
            command: Command::Help,
        });
    };
    let rest: Vec<String> = it.collect();
    if name == "--none" || (name != "default" && rest.iter().any(|a| a == "--none")) {
        return Err("'--none' only goes with 'default', for example \
                    'norse-voice-ctl default sim-podmic-usb --none'."
            .into());
    }
    let command = match name.as_str() {
        "devices" => no_args("devices", rest, Command::Devices)?,
        "profiles" => no_args("profiles", rest, Command::Profiles)?,
        "watch" => no_args("watch", rest, Command::Watch)?,
        "help" => no_args("help", rest, Command::Help)?,
        "state" => {
            let [device] = take("state", "<device>", rest)?;
            Command::State { device }
        }
        "get" => {
            let [device, param] = take("get", "<device> <param>", rest)?;
            Command::Get { device, param }
        }
        "set" => {
            let [device, param, value] = take("set", "<device> <param> <value>", rest)?;
            Command::Set {
                device,
                param,
                value,
            }
        }
        "apply" => {
            let [device, profile] = take("apply", "<device> <profile>", rest)?;
            Command::Apply { device, profile }
        }
        "save" => {
            let [device, name] = take("save", "<device> <name>", rest)?;
            Command::Save { device, name }
        }
        "default" => {
            let [device, profile] = take("default", "<device> <profile|--none>", rest)?;
            let profile = (profile != "--none").then_some(profile);
            Command::Default { device, profile }
        }
        "delete" => {
            let [profile] = take("delete", "<profile>", rest)?;
            Command::Delete { profile }
        }
        "voice-mix" => {
            let usage = "Usage: norse-voice-ctl voice-mix [status|on|off]";
            let on = match rest.as_slice() {
                [] => None,
                [one] => match one.as_str() {
                    "status" => None,
                    "on" => Some(true),
                    "off" => Some(false),
                    other => {
                        return Err(format!("'{other}' is not 'status', 'on' or 'off'. {usage}"));
                    }
                },
                _ => return Err(format!("'voice-mix' takes one word at most. {usage}")),
            };
            Command::VoiceMix { on }
        }
        "update" => {
            let usage = "<check|install>";
            let [what] = take("update", usage, rest)?;
            let install = match what.as_str() {
                "check" => false,
                "install" => true,
                other => {
                    return Err(format!(
                        "'{other}' is not 'check' or 'install'. Usage: norse-voice-ctl update {usage}"
                    ));
                }
            };
            Command::Update { install }
        }
        "kept" => {
            let [device] = take("kept", "<device>", rest)?;
            Command::Kept { device }
        }
        "resolve-settings" => {
            let usage = "<device> <use-mine|keep-microphone>";
            let [device, choice] = take("resolve-settings", usage, rest)?;
            let choice = match choice.as_str() {
                "use-mine" | "mine" => nv_ipc::KeptChoice::UseMine,
                "keep-microphone" | "keep-device" | "microphone" => nv_ipc::KeptChoice::KeepDevice,
                other => {
                    return Err(format!(
                        "'{other}' is not a choice. Usage: norse-voice-ctl resolve-settings {usage}"
                    ));
                }
            };
            Command::Resolve { device, choice }
        }
        other => {
            return Err(format!(
                "Unknown command '{other}'. Run 'norse-voice-ctl --help' for the list of commands."
            ));
        }
    };
    Ok(Cli {
        json: globals.json,
        socket: globals.socket,
        command,
    })
}

fn no_args(name: &str, rest: Vec<String>, cmd: Command) -> Result<Command, String> {
    if rest.is_empty() {
        Ok(cmd)
    } else {
        Err(format!(
            "'{name}' takes no arguments, but got '{}'.",
            rest.join(" ")
        ))
    }
}

fn take<const N: usize>(name: &str, usage: &str, rest: Vec<String>) -> Result<[String; N], String> {
    let got = rest.len();
    rest.try_into().map_err(|_| {
        let problem = if got < N {
            "is missing arguments"
        } else {
            "got too many arguments"
        };
        format!("'{name}' {problem}. Usage: norse-voice-ctl {name} {usage}")
    })
}

/// Extracts `--flag <value>` or `--flag=<value>`. Returns `Ok(None)` when `token` is not `flag`.
pub(crate) fn take_flag_value<I: Iterator<Item = String>>(
    token: &str,
    flag: &str,
    args: &mut I,
    expected: &str,
) -> Result<Option<String>, String> {
    if token == flag {
        let Some(val) = args.next().filter(|v| !v.is_empty()) else {
            return Err(format!("'{flag}' needs {expected}."));
        };
        return Ok(Some(val));
    }
    if let Some(rest) = token.strip_prefix(flag)
        && let Some(val) = rest.strip_prefix('=')
    {
        if val.is_empty() {
            return Err(format!("'{flag}=' needs {expected} after the equals sign."));
        }
        return Ok(Some(val.to_owned()));
    }
    Ok(None)
}

pub(crate) fn parse_ms(raw: &str, flag: &str) -> Result<u64, String> {
    raw.trim().parse::<u64>().map_err(|_| {
        format!("'{raw}' is not a valid millisecond value for '{flag}'. Use a whole number >= 0.")
    })
}

pub(crate) fn parse_bool_word(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

pub(crate) fn parse_toggle_flag(raw: &str, flag: &str) -> Result<bool, String> {
    parse_bool_word(raw)
        .ok_or_else(|| format!("'{raw}' is not a valid value for '{flag}'. Use on or off."))
}

/// Turns the text the user typed into a [`Value`] for this parameter, using its kind and choices.
pub fn parse_value(raw: &str, param: &ParamState) -> Result<Value, String> {
    let text = raw.trim();
    match param.kind {
        ParamKind::Toggle => parse_bool_word(text).map(Value::Bool).ok_or_else(|| {
            format!(
                "'{raw}' is not a valid value for '{}', which is a switch. Use on or off.",
                param.id
            )
        }),
        ParamKind::Range { min, max, .. } => {
            let n: f32 = text.parse().map_err(|_| {
                format!(
                    "'{raw}' is not a number. '{}' takes a number from {min} to {max}.",
                    param.id
                )
            })?;
            if !n.is_finite() {
                return Err(format!(
                    "'{raw}' is not a usable number. Give a number from {min} to {max}."
                ));
            }
            if n < min || n > max {
                return Err(format!(
                    "{n} is outside the range of '{}'. Use a number from {min} to {max}.",
                    param.id
                ));
            }
            Ok(Value::Number(n))
        }
        ParamKind::Choice => {
            if let Some(i) = param
                .choices
                .iter()
                .position(|c| c.eq_ignore_ascii_case(text))
            {
                return u8::try_from(i)
                    .map(Value::Choice)
                    .map_err(|_| "too many choices".to_string());
            }
            if let Ok(i) = text.parse::<usize>()
                && i < param.choices.len()
                && let Ok(i) = u8::try_from(i)
            {
                return Ok(Value::Choice(i));
            }
            Err(format!(
                "'{raw}' is not a choice for '{}'. Choices: {}.",
                param.id,
                choice_list(param)
            ))
        }
    }
}

/// `0 = Name, 1 = Other`.
pub fn choice_list(param: &ParamState) -> String {
    param
        .choices
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{i} = {c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Formats a value for people, using the choice name when there is one.
pub fn format_value(value: &Value, param: Option<&ParamState>) -> String {
    match (value, param) {
        (Value::Choice(i), Some(p)) => p
            .choices
            .get(usize::from(*i))
            .cloned()
            .unwrap_or_else(|| value.to_string()),
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_core::{Capability, Unit, Verification};

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn param(kind: ParamKind, choices: &[&str]) -> ParamState {
        ParamState {
            id: "p".into(),
            capability: Capability::InputGain,
            label: "P".into(),
            kind,
            choices: choices.iter().map(|c| c.to_string()).collect(),
            verification: Verification::Unverified,
            value: None,
            writable: true,
            absent: None,
        }
    }

    fn range() -> ParamKind {
        ParamKind::Range {
            min: 0.0,
            max: 60.0,
            step: 1.0,
            unit: Unit::Db,
        }
    }

    #[test]
    fn parses_voice_mix() {
        for (args, on) in [
            (&["voice-mix"][..], None),
            (&["voice-mix", "status"][..], None),
            (&["voice-mix", "on"][..], Some(true)),
            (&["voice-mix", "off", "--json"][..], Some(false)),
        ] {
            assert_eq!(
                parse_args(s(args)).unwrap().command,
                Command::VoiceMix { on },
                "{args:?}"
            );
        }
        let e = parse_args(s(&["voice-mix", "maybe"])).unwrap_err();
        assert!(e.contains("'status', 'on' or 'off'"), "{e}");
        assert!(parse_args(s(&["voice-mix", "on", "off"])).is_err());
    }

    #[test]
    fn parses_commands() {
        let c = parse_args(s(&["set", "dev", "input.gain", "-6", "--json"])).unwrap();
        assert!(c.json);
        assert_eq!(
            c.command,
            Command::Set {
                device: "dev".into(),
                param: "input.gain".into(),
                value: "-6".into()
            }
        );
        assert_eq!(
            parse_args(s(&["devices"])).unwrap().command,
            Command::Devices
        );
        assert_eq!(parse_args(s(&[])).unwrap().command, Command::Help);
        assert_eq!(
            parse_args(s(&["watch", "--help"])).unwrap().command,
            Command::Help
        );
        assert_eq!(parse_args(s(&["-V"])).unwrap().command, Command::Version);
    }

    #[test]
    fn parses_default_and_delete() {
        assert_eq!(
            parse_args(s(&["default", "dev", "Podcast voice"]))
                .unwrap()
                .command,
            Command::Default {
                device: "dev".into(),
                profile: Some("Podcast voice".into())
            }
        );
        assert_eq!(
            parse_args(s(&["default", "dev", "--none"]))
                .unwrap()
                .command,
            Command::Default {
                device: "dev".into(),
                profile: None
            }
        );
        assert_eq!(
            parse_args(s(&["delete", "Old"])).unwrap().command,
            Command::Delete {
                profile: "Old".into()
            }
        );
        assert!(parse_args(s(&["default", "dev"])).is_err());
        assert!(
            parse_args(s(&["delete", "x", "--none"]))
                .unwrap_err()
                .contains("only goes with 'default'")
        );
        assert!(parse_args(s(&["--none"])).is_err());
    }

    #[test]
    fn parses_the_kept_settings_commands() {
        assert_eq!(
            parse_args(s(&["kept", "usb-3-4"])).unwrap().command,
            Command::Kept {
                device: "usb-3-4".into()
            }
        );
        for (word, choice) in [
            ("use-mine", nv_ipc::KeptChoice::UseMine),
            ("keep-microphone", nv_ipc::KeptChoice::KeepDevice),
        ] {
            assert_eq!(
                parse_args(s(&["resolve-settings", "usb-3-4", word]))
                    .unwrap()
                    .command,
                Command::Resolve {
                    device: "usb-3-4".into(),
                    choice
                }
            );
        }
        let e = parse_args(s(&["resolve-settings", "usb-3-4", "both"])).unwrap_err();
        assert!(e.contains("use-mine|keep-microphone"), "{e}");
        assert!(parse_args(s(&["resolve-settings", "usb-3-4"])).is_err());
    }

    #[test]
    fn parses_the_socket_option_anywhere() {
        let c = parse_args(s(&["--socket", "/x/d.sock", "devices"])).unwrap();
        assert_eq!(c.socket, Some(PathBuf::from("/x/d.sock")));
        let c = parse_args(s(&["watch", "--socket=/y.sock"])).unwrap();
        assert_eq!(c.socket, Some(PathBuf::from("/y.sock")));
        assert_eq!(parse_args(s(&["devices"])).unwrap().socket, None);
        assert!(parse_args(s(&["devices", "--socket"])).is_err());
        assert!(parse_args(s(&["--socket=", "devices"])).is_err());
    }

    #[test]
    fn rejects_bad_command_lines() {
        assert!(
            parse_args(s(&["frobnicate"]))
                .unwrap_err()
                .contains("Unknown command")
        );
        assert!(
            parse_args(s(&["--nope"]))
                .unwrap_err()
                .contains("Unknown option")
        );
        assert!(
            parse_args(s(&["get", "dev"]))
                .unwrap_err()
                .contains("missing")
        );
        assert!(
            parse_args(s(&["state", "a", "b"]))
                .unwrap_err()
                .contains("too many")
        );
        assert!(parse_args(s(&["devices", "x"])).is_err());
    }

    #[test]
    fn parses_toggle_values() {
        let p = param(ParamKind::Toggle, &[]);
        assert_eq!(parse_value("on", &p), Ok(Value::Bool(true)));
        assert_eq!(parse_value("FALSE", &p), Ok(Value::Bool(false)));
        assert!(parse_value("maybe", &p).is_err());
    }

    #[test]
    fn parses_range_values() {
        let p = param(range(), &[]);
        assert_eq!(parse_value("12.5", &p), Ok(Value::Number(12.5)));
        assert!(parse_value("61", &p).unwrap_err().contains("outside"));
        assert!(
            parse_value("loud", &p)
                .unwrap_err()
                .contains("not a number")
        );
        assert!(parse_value("NaN", &p).is_err());
    }

    #[test]
    fn parses_choice_values() {
        let p = param(ParamKind::Choice, &["Off", "Soft", "Hard"]);
        assert_eq!(parse_value("soft", &p), Ok(Value::Choice(1)));
        assert_eq!(parse_value("2", &p), Ok(Value::Choice(2)));
        assert!(parse_value("3", &p).unwrap_err().contains("0 = Off"));
        assert_eq!(format_value(&Value::Choice(2), Some(&p)), "Hard");
    }
}
