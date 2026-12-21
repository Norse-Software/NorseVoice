//! `norse-voiced`: see the crate documentation of `nv_daemon`.

use norse_rustguard::{GuardBuilder, Profile};
use nv_daemon::args::{self, Command};
use std::ffi::OsString;

fn main() {
    let guard = GuardBuilder::new("norse-voiced")
        .version(env!("CARGO_PKG_VERSION"))
        .profile(Profile::Service)
        .start();
    // The sentinel registers one feature per capability, so --rustguard-features lists them.
    let sentinel = nv_guard::Sentinel::new(guard.clone());

    let all: Vec<OsString> = std::env::args_os().collect();
    if let Some(code) = norse_rustguard::cli::handle(&guard, &all) {
        drop(sentinel);
        drop(guard); // writes queued records; process::exit skips destructors
        std::process::exit(code);
    }

    let code = match args::parse(all.get(1..).unwrap_or_default()) {
        Ok(Command::Help) => {
            print!("{}", args::help());
            0
        }
        Ok(Command::Version) => {
            println!("norse-voiced {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Ok(Command::Run(opts)) => nv_daemon::run(sentinel, opts),
        Err(e) => {
            eprintln!("norse-voiced: {e}");
            2
        }
    };
    guard.flush();
    drop(guard);
    std::process::exit(code);
}
