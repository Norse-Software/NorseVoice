//! `norse-voice-update-helper`: installs a signed update as root. Started by `pkexec`, never by a
//! person. See `nv_update::helper`.

use std::process::ExitCode;

fn main() -> ExitCode {
    ExitCode::from(nv_update::helper::main())
}
