//! Disk arithmetic: bytes per second, time left, warnings and the clean stop.

use crate::wav::Format;
use std::io;
use std::path::Path;

/// Warn when less than this much recording time is left (30 minutes).
pub const WARN_BELOW_SECONDS: u64 = 30 * 60;

/// Stop cleanly when less than this is free (500 MB). We never fill the disk (CONTRIBUTING.md).
pub const STOP_BELOW_BYTES: u64 = 500_000_000;

/// Gives the free bytes on the filesystem holding a path. Tests inject a fake; the real one is
/// [`free_space`].
pub type FreeSpaceFn<'a> = &'a dyn Fn(&Path) -> io::Result<u64>;

/// What to tell the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskStatus {
    /// Plenty of room.
    Ok { seconds_left: u64 },
    /// Under 30 minutes left: "About 25 minutes of space left".
    Low { seconds_left: u64 },
    /// Under 500 MB free: stop cleanly and keep everything.
    Stop { seconds_left: u64 },
}

impl DiskStatus {
    pub fn seconds_left(&self) -> u64 {
        match *self {
            DiskStatus::Ok { seconds_left }
            | DiskStatus::Low { seconds_left }
            | DiskStatus::Stop { seconds_left } => seconds_left,
        }
    }

    pub fn should_stop(&self) -> bool {
        matches!(self, DiskStatus::Stop { .. })
    }
}

/// Bytes written per second for a set of files (the audio only; headers are negligible).
pub fn bytes_per_second(tracks: &[Format]) -> u64 {
    tracks.iter().map(Format::bytes_per_second).sum()
}

/// Seconds of recording that fit in `free_bytes`. 0 bytes per second counts as 1.
pub fn seconds_left(free_bytes: u64, bytes_per_second: u64) -> u64 {
    free_bytes / bytes_per_second.max(1)
}

/// Judges a free-space number.
pub fn assess(free_bytes: u64, bytes_per_second: u64) -> DiskStatus {
    let seconds_left = seconds_left(free_bytes, bytes_per_second);
    if free_bytes < STOP_BELOW_BYTES {
        DiskStatus::Stop { seconds_left }
    } else if seconds_left < WARN_BELOW_SECONDS {
        DiskStatus::Low { seconds_left }
    } else {
        DiskStatus::Ok { seconds_left }
    }
}

/// Asks `free` about `path` and judges the answer. Call it before start and with every
/// `fdatasync` (every 2 s) while recording.
pub fn check(path: &Path, bytes_per_second: u64, free: FreeSpaceFn<'_>) -> io::Result<DiskStatus> {
    Ok(assess(free(path)?, bytes_per_second))
}

/// Bytes available to an ordinary user on the filesystem holding `path` (`statvfs`).
pub fn free_space(path: &Path) -> io::Result<u64> {
    let st = rustix::fs::statvfs(path)?;
    Ok(st.f_bavail.saturating_mul(st.f_frsize))
}
