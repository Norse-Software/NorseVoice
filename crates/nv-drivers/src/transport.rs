//! The HID transport interface and the one way to make a report that may be sent.
//!
//! Every outgoing report is a [`CheckedReport`]. Its only constructor, [`CheckedReport::new`], runs
//! [`forbidden::check_hid_output`](crate::forbidden::check_hid_output), and every send method of
//! every transport takes a `&CheckedReport`. So a report that was not checked cannot reach a
//! transport: there is no other path to the wire.
//!
//! ```compile_fail
//! // The field is private: a report cannot be built around the check.
//! let report = nv_drivers::transport::CheckedReport(vec![0x02, b'R']);
//! ```

use crate::forbidden::{self, Blocked};
use std::fmt;
use std::time::Duration;

/// A HID report (first byte: the report id, `0` for a device without numbered reports) that has
/// passed [`forbidden::check_hid_output`]. Cannot be built any other way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedReport(Vec<u8>);

impl CheckedReport {
    /// Checks `bytes` against the block list. The only constructor.
    pub fn new(bytes: Vec<u8>) -> Result<Self, Blocked> {
        forbidden::check_hid_output(&bytes)?;
        Ok(CheckedReport(bytes))
    }

    /// The report id (the first byte).
    pub fn id(&self) -> u8 {
        self.0[0]
    }

    /// The bytes as they go on the wire (report id first).
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// Why a transport failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportError {
    /// No report arrived in time.
    Timeout,
    /// The device node failed (unplugged, permission, a short write ...).
    Io(String),
    /// The transport refused the report before sending it (it does not fit the device's own
    /// report descriptor, for example).
    Refused(String),
    /// A replay was asked for something the recording does not have (tests).
    Replay(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::Timeout => f.write_str("the device did not answer in time"),
            TransportError::Io(e) => write!(f, "the device node failed: {e}"),
            TransportError::Refused(e) => write!(f, "the report was not sent: {e}"),
            TransportError::Replay(e) => write!(f, "the recording does not match: {e}"),
        }
    }
}

impl std::error::Error for TransportError {}

/// Output and input reports: what a hidraw node does with plain `write()` and `read()`, no ioctl.
///
/// On Linux, `write()` on `/dev/hidrawN` sends an Output report: over the interrupt OUT endpoint
/// when the interface has one, else as a `SET_REPORT` (Output) on the control endpoint. `read()`
/// returns one Input report from the interrupt IN endpoint.
pub trait HidTransport: Send {
    /// Refuses (with [`TransportError::Refused`]) a report this transport would not send, before
    /// anything is read from or written to the device. Default: nothing to check.
    fn check(&mut self, _report: &CheckedReport) -> Result<(), TransportError> {
        Ok(())
    }
    /// Sends one Output report.
    fn send_output(&mut self, report: &CheckedReport) -> Result<(), TransportError>;
    /// Waits at most `timeout` for one Input report (report id first when the device numbers its
    /// reports).
    fn read_input(&mut self, timeout: Duration) -> Result<Vec<u8>, TransportError>;
}

/// Feature reports. On a hidraw node these need the `HIDIOCSFEATURE` and `HIDIOCGFEATURE` ioctls,
/// and no crate we may use offers a safe wrapper for them (rustix's `ioctl` is an `unsafe fn`, and
/// the workspace forbids unsafe code of our own). So the hidraw transport does not implement this
/// trait yet. If our own captures show that the device needs feature reports, a safe ioctl wrapper
/// is a decision for the decision log first. [`ReplayTransport`](crate::replay::ReplayTransport)
/// implements it, so codecs can be tested either way.
pub trait FeatureReports: Send {
    /// Sends one Feature report (`SET_REPORT`, Feature).
    fn send_feature(&mut self, report: &CheckedReport) -> Result<(), TransportError>;
    /// Asks for one Feature report (`GET_REPORT`, Feature) of `len` bytes, report id first.
    fn get_feature(&mut self, report_id: u8, len: usize) -> Result<Vec<u8>, TransportError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blocked_report_cannot_become_a_checked_one() {
        assert!(CheckedReport::new(vec![0x02, b'R']).is_err());
        assert!(CheckedReport::new(Vec::new()).is_err());
        let ok = CheckedReport::new(vec![0x10, 0x01]).unwrap();
        assert_eq!(ok.id(), 0x10);
        assert_eq!(ok.as_bytes(), [0x10, 0x01]);
    }
}
