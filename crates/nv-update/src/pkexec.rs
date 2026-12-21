//! Hands the checked files to the root helper through the system's own password dialog.
//!
//! The files go in on standard input, straight from this process, so the helper never opens
//! anything of ours. What the helper says comes back on its standard output.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::Downloaded;
use crate::error::{Error, ErrorKind, Result};
use crate::helper;

/// The installed root helper.
pub fn helper_path() -> Option<PathBuf> {
    helper::DIRS
        .iter()
        .map(|d| Path::new(d).join(helper::NAME))
        .find(|p| p.is_file())
}

/// The command that starts the helper as root.
fn command() -> Result<Command> {
    #[cfg(debug_assertions)]
    if let Some(p) = crate::hooks::path(crate::hooks::HELPER) {
        return Ok(Command::new(p));
    }
    let helper = helper_path().ok_or_else(|| {
        Error::new(
            ErrorKind::NotPackaged,
            format!("{} is not installed", helper::NAME),
        )
    })?;
    let mut c = crate::outside::pkexec();
    c.arg(helper);
    Ok(c)
}

/// Asks for the password and installs. Blocks until it is done. `installing` is called when the
/// package manager starts: from there on it cannot be stopped.
pub fn install(files: &Downloaded, installing: &dyn Fn()) -> Result<()> {
    run(command()?, files, installing)
}

fn run(mut cmd: Command, files: &Downloaded, installing: &dyn Fn()) -> Result<()> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            Error::new(
                ErrorKind::NoPassword,
                format!("{}: {e}", cmd.get_program().to_string_lossy()),
            )
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        // A pipe closed early (the dialog was closed, or the helper refused) is explained by the
        // answer below. The helper says only a few short lines, so nothing waits on us meanwhile.
        let _ = helper::send(&mut stdin, &files.sums, &files.sig, &files.packages);
    }
    let mut answer = None;
    if let Some(out) = child.stdout.take() {
        for l in BufReader::new(out)
            .lines()
            .map_while(std::result::Result::ok)
        {
            match l.as_str() {
                "started" => {}
                "installing" => installing(),
                _ => answer = Some(l),
            }
        }
    }
    let mut said = String::new();
    if let Some(e) = child.stderr.take() {
        let _ = e.take(16 << 10).read_to_string(&mut said);
    }
    let status = child.wait().map_err(|e| Error::io("pkexec", &e))?;
    let answer = answer.unwrap_or_default();
    if answer.starts_with("installed ") && status.success() {
        return Ok(());
    }
    if let Some((code, text)) = answer
        .strip_prefix("error ")
        .and_then(|a| a.split_once(' '))
    {
        let kind = ErrorKind::from_code(code).unwrap_or(ErrorKind::Refused);
        return Err(Error::new(kind, text));
    }
    let said = said.trim();
    Err(match status.code() {
        // pkexec: 126 the dialog was closed, 127 it could not ask, or the person may not.
        Some(126) => Error::new(ErrorKind::Cancelled, "the password dialog was closed"),
        Some(127) => Error::new(ErrorKind::NoPassword, said),
        _ => Error::new(ErrorKind::Refused, format!("{status}: {said}")),
    })
}
