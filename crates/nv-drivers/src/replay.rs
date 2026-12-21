//! [`ReplayTransport`]: serves the HID transfers of a recorded fixture (the JSON that
//! `norse-voice-re export-fixture` writes, format `norse-voice-fixture-1`), so that a codec test is
//! data only: the fixture from our own capture, the parameter, and the value Central showed.
//!
//! The replay is strict. Every report the code under test sends must be the next host-to-device
//! report in the recording, byte for byte; a read returns the next device-to-host report, but only
//! when no recorded send comes before it (until then the device "has not answered yet", which is a
//! timeout). Transfers that are not HID reports (descriptors, audio class requests) are skipped.
//!
//! HID control requests are recognised by their setup packet alone: `SET_REPORT` is
//! `bmRequestType 0x21, bRequest 0x09` and `GET_REPORT` is `0xA1, 0x01` (HID 1.11, section 7.2).
//! The audio class uses other `bRequest` values for those request types, but the interface number
//! (`wIndex`) is the safer filter: give [`ReplayFilter::interface`] from `norse-voice-re summary`.

use crate::transport::{CheckedReport, FeatureReports, HidTransport, TransportError};
use serde::Deserialize;
use std::fmt;
use std::time::Duration;

/// The fixture format this reader understands.
pub const FORMAT: &str = "norse-voice-fixture-1";

#[derive(Deserialize)]
struct Fixture {
    format: String,
    transfers: Vec<Transfer>,
}

#[derive(Deserialize)]
struct Transfer {
    device: u16,
    ep: u8,
    kind: String,
    dir: String,
    setup: Option<Setup>,
    data_hex: String,
}

#[derive(Clone, Copy, Deserialize)]
struct Setup {
    bm_request_type: u8,
    b_request: u8,
    w_value: u16,
    w_index: u16,
}

/// Which transfers of a fixture to replay.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplayFilter {
    /// Only this USB address (from `norse-voice-re summary`).
    pub device: Option<u16>,
    /// Only control requests to this interface (`wIndex`), in the numbering of the capture.
    pub interface: Option<u16>,
}

/// HID report types in `wValue`'s high byte.
const OUTPUT: u8 = 2;
const FEATURE: u8 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    /// An Output report (SET_REPORT Output, or interrupt OUT).
    Output(Vec<u8>),
    /// An Input report (interrupt IN).
    Input(Vec<u8>),
    /// SET_REPORT Feature.
    SetFeature(Vec<u8>),
    /// GET_REPORT Feature and the answer.
    GetFeature(Vec<u8>),
}

impl Step {
    fn is_from_host(&self) -> bool {
        matches!(self, Step::Output(_) | Step::SetFeature(_))
    }
}

/// Why a fixture could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayError(pub String);

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the fixture cannot be replayed: {}", self.0)
    }
}

impl std::error::Error for ReplayError {}

/// A transport that plays back a recording. See the module documentation.
#[derive(Debug)]
pub struct ReplayTransport {
    steps: Vec<Step>,
    next: usize,
}

impl ReplayTransport {
    /// Reads a fixture (the JSON text) and keeps its HID reports.
    pub fn from_json(json: &str, filter: &ReplayFilter) -> Result<Self, ReplayError> {
        let fixture: Fixture =
            serde_json::from_str(json).map_err(|e| ReplayError(e.to_string()))?;
        if fixture.format != FORMAT {
            return Err(ReplayError(format!(
                "the format is {:?}, not {FORMAT:?}",
                fixture.format
            )));
        }
        let mut steps = Vec::new();
        for t in fixture.transfers {
            if filter.device.is_some_and(|d| d != t.device) {
                continue;
            }
            let data = parse_hex(&t.data_hex)?;
            let step = match (t.kind.as_str(), t.dir.as_str(), t.setup) {
                ("interrupt", "In", _) if t.ep & 0x80 != 0 => Step::Input(data),
                ("interrupt", "Out", _) if t.ep & 0x80 == 0 => Step::Output(data),
                ("control", _, Some(s)) => {
                    if filter.interface.is_some_and(|i| i != s.w_index) {
                        continue;
                    }
                    let (kind, id) = ((s.w_value >> 8) as u8, (s.w_value & 0xFF) as u8);
                    match (s.bm_request_type, s.b_request, kind) {
                        (0x21, 0x09, OUTPUT) => Step::Output(with_id(id, data)),
                        (0x21, 0x09, FEATURE) => Step::SetFeature(with_id(id, data)),
                        (0xA1, 0x01, FEATURE) => Step::GetFeature(with_id(id, data)),
                        _ => continue,
                    }
                }
                _ => continue,
            };
            steps.push(step);
        }
        Ok(ReplayTransport { steps, next: 0 })
    }

    /// True when every recorded report was sent or read.
    pub fn finished(&self) -> bool {
        self.next == self.steps.len()
    }

    /// How many recorded reports are left.
    pub fn remaining(&self) -> usize {
        self.steps.len() - self.next
    }

    fn expect_from_host(&mut self, want: Step) -> Result<(), TransportError> {
        match self.steps.get(self.next) {
            Some(s) if *s == want => {
                self.next += 1;
                Ok(())
            }
            Some(s) => Err(TransportError::Replay(format!(
                "sent {want:?}, but the recording has {s:?} next"
            ))),
            None => Err(TransportError::Replay(format!(
                "sent {want:?} after the end of the recording"
            ))),
        }
    }
}

/// The bytes as hidraw sees them: report id first. With numbered reports the data stage of a
/// `SET_REPORT`/`GET_REPORT` already starts with the id; without (id 0), hidraw puts a 0 in front.
fn with_id(id: u8, data: Vec<u8>) -> Vec<u8> {
    if id != 0 && data.first() == Some(&id) {
        data
    } else {
        let mut v = Vec::with_capacity(data.len() + 1);
        v.push(id);
        v.extend(data);
        v
    }
}

fn parse_hex(text: &str) -> Result<Vec<u8>, ReplayError> {
    text.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).map_err(|_| ReplayError(format!("bad byte {b:?}"))))
        .collect()
}

impl HidTransport for ReplayTransport {
    fn send_output(&mut self, report: &CheckedReport) -> Result<(), TransportError> {
        self.expect_from_host(Step::Output(report.as_bytes().to_vec()))
    }

    fn read_input(&mut self, _timeout: Duration) -> Result<Vec<u8>, TransportError> {
        match self.steps.get(self.next) {
            Some(Step::Input(data)) => {
                let data = data.clone();
                self.next += 1;
                Ok(data)
            }
            // The device answers only after the next recorded send.
            Some(_) | None => Err(TransportError::Timeout),
        }
    }
}

impl FeatureReports for ReplayTransport {
    fn send_feature(&mut self, report: &CheckedReport) -> Result<(), TransportError> {
        self.expect_from_host(Step::SetFeature(report.as_bytes().to_vec()))
    }

    fn get_feature(&mut self, report_id: u8, len: usize) -> Result<Vec<u8>, TransportError> {
        match self.steps.get(self.next) {
            Some(Step::GetFeature(data)) if data.first() == Some(&report_id) => {
                let data = data.clone();
                self.next += 1;
                Ok(data.into_iter().take(len).collect())
            }
            Some(s) if s.is_from_host() || matches!(s, Step::GetFeature(_)) => {
                Err(TransportError::Replay(format!(
                    "asked for feature report {report_id:#04x}, but the recording has {s:?} next"
                )))
            }
            _ => Err(TransportError::Replay(format!(
                "asked for feature report {report_id:#04x}, which the recording does not have"
            ))),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A tiny synthetic fixture in the format `norse-voice-re export-fixture` writes. The report
    /// ids and bytes are made up; they are not any device's protocol.
    pub(crate) const SYNTHETIC: &str = r#"{
      "format": "norse-voice-fixture-1",
      "max_payload_bytes": 256,
      "transfers": [
        {"t": 0.0, "device": 5, "ep": 0, "kind": "control", "dir": "In",
         "setup": {"bm_request_type": 129, "b_request": 6, "w_value": 8704, "w_index": 3, "w_length": 25},
         "name": "GET_DESCRIPTOR", "data_hex": "06 00 ff"},
        {"t": 1.0, "device": 5, "ep": 0, "kind": "control", "dir": "Out",
         "setup": {"bm_request_type": 33, "b_request": 1, "w_value": 512, "w_index": 512, "w_length": 2},
         "name": "SET_CUR", "data_hex": "00 28"},
        {"t": 2.0, "device": 5, "ep": 0, "kind": "control", "dir": "Out",
         "setup": {"bm_request_type": 33, "b_request": 9, "w_value": 528, "w_index": 3, "w_length": 3},
         "name": "SET_REPORT", "data_hex": "10 aa 01"},
        {"t": 2.01, "device": 5, "ep": 129, "kind": "interrupt", "dir": "In",
         "setup": null, "name": null, "data_hex": "11 aa 2a"},
        {"t": 3.0, "device": 7, "ep": 129, "kind": "interrupt", "dir": "In",
         "setup": null, "name": null, "data_hex": "99"}
      ],
      "dropped": {"string_descriptors": 1, "too_large": 0, "not_relevant": 3}
    }"#;

    pub(crate) fn synthetic() -> ReplayTransport {
        ReplayTransport::from_json(
            SYNTHETIC,
            &ReplayFilter {
                device: Some(5),
                interface: Some(3),
            },
        )
        .unwrap()
    }

    #[test]
    fn keeps_only_hid_reports_of_the_chosen_device_and_interface() {
        let r = synthetic();
        assert_eq!(
            r.steps,
            [
                Step::Output(vec![0x10, 0xaa, 0x01]),
                Step::Input(vec![0x11, 0xaa, 0x2a])
            ]
        );
    }

    #[test]
    fn replays_in_order_and_refuses_anything_else() {
        let mut r = synthetic();
        // Nothing to read before the recorded send.
        assert_eq!(r.read_input(Duration::ZERO), Err(TransportError::Timeout));
        let wrong = CheckedReport::new(vec![0x10, 0xab, 0x01]).unwrap();
        assert!(matches!(
            r.send_output(&wrong),
            Err(TransportError::Replay(_))
        ));
        let right = CheckedReport::new(vec![0x10, 0xaa, 0x01]).unwrap();
        r.send_output(&right).unwrap();
        assert_eq!(r.read_input(Duration::ZERO).unwrap(), [0x11, 0xaa, 0x2a]);
        assert!(r.finished());
        assert!(matches!(
            r.send_output(&right),
            Err(TransportError::Replay(_))
        ));
    }

    #[test]
    fn rejects_other_formats_and_bad_hex() {
        let other = SYNTHETIC.replace("norse-voice-fixture-1", "something-else");
        assert!(ReplayTransport::from_json(&other, &ReplayFilter::default()).is_err());
        let bad = SYNTHETIC.replace("10 aa 01", "10 zz 01");
        assert!(ReplayTransport::from_json(&bad, &ReplayFilter::default()).is_err());
    }

    #[test]
    fn unnumbered_reports_get_a_zero_in_front() {
        assert_eq!(with_id(0, vec![1, 2]), [0, 1, 2]);
        assert_eq!(with_id(4, vec![4, 2]), [4, 2]);
        assert_eq!(with_id(4, vec![1, 2]), [4, 1, 2]);
    }
}
