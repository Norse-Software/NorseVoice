//! The command line of `norse-voiced`, parsed by hand (no argument library).

use nv_core::DeviceModel;
use std::ffi::OsString;
use std::path::PathBuf;

/// What the service was asked to do.
#[derive(Debug, PartialEq)]
pub enum Command {
    /// Run the service.
    Run(Options),
    /// Print the help text.
    Help,
    /// Print the version.
    Version,
}

/// Options for a run.
#[derive(Debug, Default, PartialEq)]
pub struct Options {
    /// Simulated devices to add at start (`--sim podmic-usb,wireless-micro`).
    pub sim: Vec<&'static DeviceModel>,
    /// Socket path (`--socket`), instead of `$XDG_RUNTIME_DIR/norse-voice/daemon.sock`.
    pub socket: Option<PathBuf>,
    /// A sysfs-like folder to scan instead of `/sys/bus/usb/devices` (`--usb-root`, for tests).
    pub usb_root: Option<PathBuf>,
    /// Never open a real device (`--no-hardware`): devices on the bus are only listed.
    pub no_hardware: bool,
    /// A folder to look for hidraw nodes in instead of `/sys/class/hidraw` (`--hidraw-root`, tests).
    pub hidraw_root: Option<PathBuf>,
    /// A folder to find device nodes in instead of `/dev` (`--dev-root`, tests).
    pub dev_root: Option<PathBuf>,
    /// The audio engine binary (`--engine`), instead of looking next to the service.
    pub engine: Option<PathBuf>,
    /// Synthetic sound instead of PipeWire (`--audio-fake <recipe>`, tests and demos).
    pub audio_fake: Option<String>,
}

impl Options {
    /// Where to look for the devices' control nodes, or `None` when real devices must not be
    /// opened: with `--no-hardware`, and when `--usb-root` points at a fake bus without
    /// `--hidraw-root` (a fake bus must never be matched against the real hidraw nodes).
    pub fn hardware(&self) -> Option<nv_drivers::hidraw::SysRoots> {
        if self.no_hardware || (self.usb_root.is_some() && self.hidraw_root.is_none()) {
            return None;
        }
        let real = nv_drivers::hidraw::SysRoots::default();
        Some(nv_drivers::hidraw::SysRoots {
            hidraw_class: self.hidraw_root.clone().unwrap_or(real.hidraw_class),
            dev: self.dev_root.clone().unwrap_or(real.dev),
        })
    }
}

/// The help text.
pub fn help() -> String {
    let models: Vec<&str> = nv_drivers::models::ALL.iter().map(|m| m.key).collect();
    format!(
        "norse-voiced {version}: the Norse Voice service. It owns the microphones and the profiles;
the app, the tray, norse-voice-ctl and the MCP server talk to it over a local socket.

Usage: norse-voiced [options]

Options:
  --sim <models>      Add simulated devices, comma separated ({models})
  --socket <path>     Listen on this socket instead of $XDG_RUNTIME_DIR/norse-voice/daemon.sock
  --usb-root <dir>    Look for USB devices in this folder instead of /sys/bus/usb/devices (tests)
  --hidraw-root <dir> Look for HID nodes in this folder instead of /sys/class/hidraw (tests)
  --dev-root <dir>    Look for device nodes in this folder instead of /dev (tests)
  --no-hardware       Never open a real device; devices on the bus are only listed
  --engine <path>     The audio engine to start for meters (default: norse-voice-engine next
                      to this program, then /usr/libexec/norse-voice and /usr/lib/norse-voice)
  --audio-fake <spec> Meters show synthetic sound, never a real device (tests and demos);
                      for example signal=sine,level=-20 or \"\" for the default
  --rustguard-help    Options for the log, bug reports and the sentinel's features
  -h, --help          Show this help
  -V, --version       Show the version

A real device with a driver is bound to its HID control node when this user may open it (the
udev rule gives access). Nothing is sent to it when it connects, and no setting is read or
written before it is verified against our own captures.
",
        version = env!("CARGO_PKG_VERSION"),
        models = models.join(", "),
    )
}

/// Parses the arguments after the program name.
pub fn parse(args: &[OsString]) -> Result<Command, String> {
    let mut opts = Options::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let arg = arg
            .to_str()
            .ok_or_else(|| format!("{} is not valid text", arg.to_string_lossy()))?;
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
            _ => (arg, None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match inline.clone() {
                Some(v) => Ok(v),
                None => it
                    .next()
                    .and_then(|v| v.to_str().map(str::to_owned))
                    .ok_or_else(|| format!("{name} needs a value; see --help")),
            }
        };
        match flag {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--sim" => {
                for key in value("--sim")?
                    .split(',')
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                {
                    let model = nv_drivers::models::by_key(key).ok_or_else(|| {
                        let known: Vec<&str> =
                            nv_drivers::models::ALL.iter().map(|m| m.key).collect();
                        format!(
                            "there is no device model called {key}; try {}",
                            known.join(", ")
                        )
                    })?;
                    opts.sim.push(model);
                }
            }
            "--socket" => opts.socket = Some(PathBuf::from(value("--socket")?)),
            "--usb-root" => opts.usb_root = Some(PathBuf::from(value("--usb-root")?)),
            "--hidraw-root" => opts.hidraw_root = Some(PathBuf::from(value("--hidraw-root")?)),
            "--dev-root" => opts.dev_root = Some(PathBuf::from(value("--dev-root")?)),
            "--no-hardware" => opts.no_hardware = true,
            "--engine" => opts.engine = Some(PathBuf::from(value("--engine")?)),
            "--audio-fake" => {
                let spec = value("--audio-fake")?;
                nv_audio::fake::FakeSpec::parse(&spec)
                    .map_err(|e| format!("--audio-fake {spec}: {e}"))?;
                opts.audio_fake = Some(spec);
            }
            other => return Err(format!("unknown option {other}; see --help")),
        }
    }
    Ok(Command::Run(opts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Command, String> {
        parse(&args.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn parses_sim_and_socket_in_both_forms() {
        let Ok(Command::Run(o)) =
            p(&["--sim", "podmic-usb,wireless-micro", "--socket=/run/x.sock"])
        else {
            panic!("expected a run")
        };
        assert_eq!(
            o.sim.iter().map(|m| m.key).collect::<Vec<_>>(),
            ["podmic-usb", "wireless-micro"]
        );
        assert_eq!(o.socket, Some(PathBuf::from("/run/x.sock")));
    }

    #[test]
    fn help_version_and_mistakes() {
        assert_eq!(p(&["--help"]), Ok(Command::Help));
        assert_eq!(p(&["-V"]), Ok(Command::Version));
        assert!(p(&["--sim", "toaster"]).unwrap_err().contains("toaster"));
        assert!(p(&["--socket"]).unwrap_err().contains("needs a value"));
        assert!(p(&["--frobnicate"]).unwrap_err().contains("unknown option"));
        assert_eq!(p(&[]), Ok(Command::Run(Options::default())));
        let Ok(Command::Run(o)) = p(&["--audio-fake=layout=left", "--engine", "/x/e"]) else {
            panic!("expected a run")
        };
        assert_eq!(o.audio_fake.as_deref(), Some("layout=left"));
        assert_eq!(o.engine, Some(PathBuf::from("/x/e")));
        assert!(
            p(&["--audio-fake", "signal=noise"])
                .unwrap_err()
                .contains("noise")
        );
    }

    #[test]
    fn real_devices_are_opened_only_when_allowed() {
        use nv_drivers::hidraw::SysRoots;
        let run = |args: &[&str]| match p(args) {
            Ok(Command::Run(o)) => o,
            other => panic!("{other:?}"),
        };
        assert_eq!(run(&[]).hardware(), Some(SysRoots::default()));
        assert_eq!(run(&["--no-hardware"]).hardware(), None);
        // A fake bus is never matched against the real hidraw nodes.
        assert_eq!(run(&["--usb-root", "/x/usb"]).hardware(), None);
        let o = run(&[
            "--usb-root",
            "/x/usb",
            "--hidraw-root",
            "/x/hid",
            "--dev-root=/x/dev",
        ]);
        assert_eq!(
            o.hardware(),
            Some(SysRoots {
                hidraw_class: PathBuf::from("/x/hid"),
                dev: PathBuf::from("/x/dev"),
            })
        );
        assert_eq!(
            run(&["--no-hardware", "--hidraw-root", "/x"]).hardware(),
            None
        );
    }
}
