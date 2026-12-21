//! `norse-voice`: the control panel of Norse Voice (D1, D3).
//!
//! A client of the service `norse-voiced`. With `--demo` it runs simulated devices inside the app
//! instead, behind the same safety layer, for development and screenshots. `--tray` shows the tray
//! icon (service mode, D3) and `--mini` the mini window.

mod access;
mod app;
mod autostart;
mod backend;
mod brand;
mod cards;
mod demo;
mod filebrowser;
mod icons;
mod illustration;
mod instance;
mod ipc;
mod keys_ui;
// --- live ---
mod live;
mod look;
mod look_pro;
mod mini;
mod model;
mod models_ui;
mod osd;
mod polkit;
mod prompter_window;
mod settings_processing;
// --- soundboard ---
mod soundboard;
mod studio;
mod throttle;
mod tray;
mod updates;
mod watch;
mod widgets;

use eframe::egui;
use std::process::ExitCode;

const HELP: &str = "\
norse-voice: control panel for USB microphones

Usage: norse-voice [options]

Options:
  --tray            Run the tray (service mode): hidden until a microphone is connected,
                    then an icon with what that microphone has. Opening the app tries to make sure
                    it starts at login where the session allows; Settings turns that off. Needs norse-voiced.
  --mini            Open the mini window: mute and gain in a small window.
  --demo            Simulated PodMic USB and Wireless Micro inside the app. Nothing is sent
                    to hardware, and profiles are kept in memory only.
  --demo-detected   Like --demo, plus a PodMic USB that is seen but not controllable.
  --demo-empty      Like --demo, but with no devices (the empty screen).
  --udev-rule       Print the udev rule that gives the logged-in user access to the
                    microphones (the app's Set up access button installs the same).
  -h, --help        Show this help.
  -V, --version     Show the version.

Without --demo the app talks to the service norse-voiced. Start it with
  systemctl --user start norse-voiced
or run norse-voiced in a terminal.";

/// What to show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Surface {
    /// The main window.
    #[default]
    Window,
    /// The mini window.
    Mini,
    /// The tray icon.
    Tray,
}

/// What the command line asked for.
#[derive(Debug, PartialEq, Eq)]
enum Run {
    App {
        surface: Surface,
        demo: Option<demo::DemoSetup>,
    },
    Help,
    Version,
    UdevRule,
    /// The window, after restarting the service and the tray.
    AfterUpdate,
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Run, String> {
    let mut surface = Surface::Window;
    let mut demo: Option<demo::DemoSetup> = None;
    let mut after_update = false;
    for a in args {
        match a.as_str() {
            "-h" | "--help" => return Ok(Run::Help),
            "-V" | "--version" => return Ok(Run::Version),
            "--udev-rule" => return Ok(Run::UdevRule),
            "--tray" => surface = Surface::Tray,
            "--mini" => surface = Surface::Mini,
            // Not in the help: only "Restart Norse Voice" uses it.
            updates::restart::OPTION => after_update = true,
            "--demo" => demo = Some(demo.unwrap_or_default()),
            "--demo-detected" => {
                demo = Some(demo::DemoSetup {
                    detected: true,
                    ..demo.unwrap_or_default()
                });
            }
            "--demo-empty" => {
                demo = Some(demo::DemoSetup {
                    empty: true,
                    ..demo.unwrap_or_default()
                });
            }
            other => {
                return Err(format!(
                    "Unknown option {other}. Run norse-voice --help to see the options."
                ));
            }
        }
    }
    if surface == Surface::Tray && demo.is_some() {
        return Err(
            "The tray talks to the service norse-voiced, so --demo does not work with --tray. \
             Use --demo or --mini --demo instead."
                .into(),
        );
    }
    if after_update {
        return match (surface, demo) {
            (Surface::Window, None) => Ok(Run::AfterUpdate),
            _ => Err(format!(
                "{} takes no other option.",
                updates::restart::OPTION
            )),
        };
    }
    Ok(Run::App { surface, demo })
}

fn main() -> ExitCode {
    let run = match parse(std::env::args().skip(1)) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let (surface, setup) = match run {
        Run::Help => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Run::Version => {
            println!("norse-voice {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Run::UdevRule => {
            print!("{}", access::RULE);
            return ExitCode::SUCCESS;
        }
        Run::AfterUpdate => {
            updates::restart::take_over();
            (Surface::Window, None)
        }
        Run::App { surface, demo } => (surface, demo),
    };
    match surface {
        Surface::Tray => tray::run(),
        Surface::Window => window(setup),
        Surface::Mini => mini_window(setup),
    }
}

fn backend_for(ctx: &egui::Context, setup: Option<demo::DemoSetup>) -> Box<dyn backend::Backend> {
    match setup {
        Some(s) => Box::new(demo::DemoBackend::new(s)),
        None => Box::new(ipc::IpcBackend::new(ctx.clone())),
    }
}

fn window(setup: Option<demo::DemoSetup>) -> ExitCode {
    // Tells the tray a window is open; a second window still opens if asked for directly.
    let _held = instance::hold(instance::Window::Main);
    // RustGuard knows at once which password helper this session has (D14).
    let guard = norse_rustguard::GuardBuilder::new("norse-voice").start();
    let password = polkit::probe();
    let _access_feature = polkit::report(&guard, &password);
    // And whether a notification service can show the transmitter message (D17). The demo
    // touches nothing outside the app.
    let messages = match setup {
        None => osd::Prefs::standard(),
        Some(_) => osd::Prefs::default(),
    };
    let _osd_feature = osd::report(&guard, messages.server);
    // And whether the tray starts at login and can be shown; it is set right at once (D15).
    let (tray, _tray_features) = match setup {
        None => autostart::startup(&guard, password.desktop.clone()),
        // The demo touches nothing outside the app.
        Some(_) => {
            let s = autostart::Status::default();
            let f = autostart::report(&guard, &s);
            (s, f)
        }
    };
    // The demo asks nobody about updates and touches nothing outside the app.
    let updates = match setup {
        None => updates::Updates::standard(),
        Some(_) => updates::Updates::default(),
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("norse-voice")
            .with_title("Voice")
            .with_transparent(true)
            .with_inner_size([1120.0, 760.0])
            .with_min_inner_size([640.0, 440.0]),
        ..Default::default()
    };
    let result = eframe::run_native(
        "Voice",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            let backend = backend_for(&ctx, setup);
            Ok(Box::new(
                app::NorseVoiceApp::new(&ctx, backend, look::default_path())
                    .with_password_helper(password)
                    .with_tray(tray)
                    .with_messages(messages)
                    .with_updates(updates)
                    .with_keys(nv_keys::KeyStore::from_default_env()),
            ))
        }),
    );
    exit_for(result)
}

fn mini_window(setup: Option<demo::DemoSetup>) -> ExitCode {
    let _held = instance::hold(instance::Window::Mini);
    // Opening the mini window also makes sure the tray starts at login (D15).
    let guard = norse_rustguard::GuardBuilder::new("norse-voice-mini").start();
    let _tray = setup
        .is_none()
        .then(|| autostart::startup(&guard, polkit::probe().desktop));
    let look = look::default_path()
        .as_deref()
        .map(look::load)
        .unwrap_or_default();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("norse-voice")
            .with_title(mini::TITLE)
            .with_inner_size(mini::SIZE)
            .with_min_inner_size(mini::SIZE)
            .with_resizable(false),
        ..Default::default()
    };
    let result = eframe::run_native(
        mini::TITLE,
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            let backend = backend_for(&ctx, setup);
            Ok(Box::new(mini::MiniApp::new(&ctx, backend, look)))
        }),
    );
    exit_for(result)
}

fn exit_for(result: eframe::Result) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!(
                "Norse Voice could not open its window: {e}. It needs a Wayland or X11 desktop \
                 session with OpenGL. Check that you are running it inside your desktop."
            );
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use demo::DemoSetup;

    fn p(args: &[&str]) -> Result<Run, String> {
        parse(args.iter().map(|s| (*s).to_owned()))
    }

    fn app(surface: Surface, demo: Option<DemoSetup>) -> Result<Run, String> {
        Ok(Run::App { surface, demo })
    }

    #[test]
    fn command_line() {
        assert_eq!(p(&[]), app(Surface::Window, None));
        assert_eq!(
            p(&["--demo"]),
            app(Surface::Window, Some(DemoSetup::default()))
        );
        assert_eq!(
            p(&["--demo", "--demo-detected"]),
            app(
                Surface::Window,
                Some(DemoSetup {
                    detected: true,
                    empty: false
                })
            )
        );
        assert_eq!(
            p(&["--demo-empty"]),
            app(
                Surface::Window,
                Some(DemoSetup {
                    detected: false,
                    empty: true
                })
            )
        );
        assert_eq!(p(&["--help", "--bogus"]), Ok(Run::Help));
        assert_eq!(p(&["--udev-rule"]), Ok(Run::UdevRule));
        assert!(p(&["--bogus"]).is_err());
        assert_eq!(p(&["--after-update"]), Ok(Run::AfterUpdate));
        assert!(p(&["--after-update", "--demo"]).is_err());
    }

    #[test]
    fn tray_and_mini() {
        assert_eq!(p(&["--tray"]), app(Surface::Tray, None));
        assert_eq!(p(&["--mini"]), app(Surface::Mini, None));
        assert_eq!(
            p(&["--mini", "--demo"]),
            app(Surface::Mini, Some(DemoSetup::default()))
        );
        assert!(
            p(&["--tray", "--demo"]).is_err(),
            "the tray needs the service"
        );
    }
}
