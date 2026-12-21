//! `norse-voice-ctl update check` and `update install` (D17.59): the same path as the app's
//! Updates card. The service is asked only whether a recording is open; it need not run.

use crate::json_line;
use nv_update::job::{Plan, Stage, asked};
use nv_update::prefs::Prefs;
use nv_update::{Config, Error, detect, download, pkexec, plain_notes, recording, release_page};
use std::cell::Cell;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::Arc;

pub fn run(install: bool, json: bool, socket: Option<&Path>) -> io::Result<()> {
    let cfg = Config::standard();
    let c = asked(&cfg, &Prefs::standard()).map_err(io::Error::other)?;
    let this = detect::this_copy();
    let latest = &c.release.version;
    let page = release_page(latest);
    let mut out = io::stdout().lock();
    if !install || !c.update_available() {
        if json {
            return json_line(&mut out, &nv_update::answer(&c, this));
        }
        if !c.update_available() {
            return writeln!(out, "Norse Voice {} is the newest version.", c.current);
        }
        writeln!(
            out,
            "Norse Voice {latest} is available. You have {}.",
            c.current
        )?;
        let notes = plain_notes(&c.release.notes, 1200);
        if !notes.is_empty() {
            writeln!(out, "\n{notes}\n")?;
        }
        writeln!(out, "Release page: {page}")?;
        return match (this.format(), this.why_not()) {
            (Some(f), _) => writeln!(
                out,
                "Installed as {}. Install it with 'norse-voice-ctl update install'.",
                f.plain()
            ),
            (None, why) => writeln!(out, "{}", why.unwrap_or_default()),
        };
    }

    let socket = socket.map(Path::to_path_buf);
    let plan = Plan {
        cfg,
        install: this,
        dir: download::cache_dir().ok_or_else(|| io::Error::other("no cache folder"))?,
        allowed: Arc::new(move || recording::refuse(socket.as_deref())),
        installer: Arc::new(pkexec::install),
    };
    let shown = Cell::new(u64::MAX);
    let tty = io::stderr().is_terminal();
    let say = |stage: Stage| {
        match stage {
            Stage::Downloading(done, total) => {
                let percent = done * 100 / total.max(1);
                if tty && percent != shown.replace(percent) {
                    eprint!("\rDownloading Norse Voice {latest}: {percent} %");
                }
            }
            Stage::Asking => {
                if tty {
                    eprintln!();
                }
                eprintln!("The package is signed by Norse Software. Waiting for the password...");
            }
            Stage::Installing => eprintln!("Installing. Do not turn the computer off."),
        }
        true
    };
    let failed = |e: Error| io::Error::other(format!("{e} Release page: {page}"));
    plan.run(&c, &say).map_err(failed)?;
    if json {
        return json_line(
            &mut out,
            &serde_json::json!({ "installed": latest.to_string(), "restart_needed": true }),
        );
    }
    writeln!(
        out,
        "Norse Voice {latest} is installed. To use it, close the app and run \
         'systemctl --user restart norse-voiced norse-voice-tray' (without systemd: log out and in)."
    )
}
