//! Is a recording open? Asked of the service before an update installs or restarts anything.

use std::io::ErrorKind as Io;
use std::path::Path;

use nv_ipc::{Client, Request, Response, StudioTransportState};

use crate::error::{Error, ErrorKind, Result};

/// `Ok(true)` while a take is counting in, recording or paused. The service does the recording, so
/// when it does not run there is none.
pub fn is_open(socket: Option<&Path>) -> std::io::Result<bool> {
    let client = match socket {
        Some(p) => Client::connect_to(p, "update"),
        None => Client::connect("update"),
    };
    let mut client = match client {
        Ok(c) => c,
        Err(e) if matches!(e.kind(), Io::NotFound | Io::ConnectionRefused) => return Ok(false),
        Err(e) => return Err(e),
    };
    match client.call(&Request::StudioStatus)? {
        Response::StudioStatus { status } => Ok(matches!(
            status.state,
            StudioTransportState::CountIn
                | StudioTransportState::Recording
                | StudioTransportState::Paused
        )),
        Response::Error { message } => Err(std::io::Error::other(message)),
        other => Err(std::io::Error::other(format!("{other:?}"))),
    }
}

/// Refuses while a recording is open, and also when the service cannot say.
pub fn refuse(socket: Option<&Path>) -> Result<()> {
    match is_open(socket) {
        Ok(false) => Ok(()),
        Ok(true) => Err(Error::new(ErrorKind::Recording, "a take is open")),
        Err(e) => Err(Error::new(
            ErrorKind::Recording,
            format!("the service did not say whether a take is open: {e}"),
        )),
    }
}
