//! Codecs: how a parameter becomes report bytes and back. No I/O here; a codec is tested with data
//! alone (see [`ReplayTransport`](crate::replay::ReplayTransport)).
//!
//! Encodings come only from our own captures (CONTRIBUTING.md; `docs/CAPTURING.md`). A codec
//! answers [`CodecError::NotCaptured`] for every parameter it has no verified encoding for.

use crate::forbidden::AllowedReport;
use nv_core::{ParamSpec, Value};
use std::fmt;
use std::time::Duration;

/// One report a codec wants sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The report, report id first. The driver checks it against the block list before anything
    /// else happens to it.
    pub report: Vec<u8>,
    /// True when the device answers with an Input report that [`Codec::decode`] must see.
    pub await_reply: bool,
}

/// What an incoming report means for the parameter asked about.
#[derive(Clone, Debug, PartialEq)]
pub enum Decoded {
    /// The parameter's value.
    Value(Value),
    /// The device accepted a change and reports no value.
    Ack,
    /// The device answered and refused (the text says why, in plain English).
    Refused(String),
    /// The device answered with a value our own captures have not shown for this parameter. It is
    /// never guessed: the text says which bytes came back (plain English).
    Unknown(String),
    /// The report is about something else; keep waiting.
    NotMine,
}

/// Why a codec could not encode or decode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodecError {
    /// We have no encoding from our own captures for this parameter yet.
    NotCaptured {
        /// The parameter id.
        param: &'static str,
    },
    /// The value cannot be encoded (outside what our captures cover).
    Value(String),
    /// The parameter is only ever read: our captures show no write for it (the text says why).
    ReadOnly {
        /// The parameter id.
        param: &'static str,
        /// Why, in plain English.
        why: &'static str,
    },
    /// The parameter is not a HID report of this device at all (a USB audio control, or a
    /// setting RØDE's own app does not have); the text says which.
    NoReport {
        /// The parameter id.
        param: &'static str,
        /// Why, in plain English.
        why: &'static str,
    },
    /// The report does not have the shape the codec expects.
    Malformed(String),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CodecError::NotCaptured { param } => write!(
                f,
                "{param} has no encoding yet: it comes only from our own USB captures \
                 (see `docs/CAPTURING.md`)"
            ),
            CodecError::Value(e) => write!(f, "the value cannot be encoded: {e}"),
            CodecError::ReadOnly { param, why } => write!(f, "{param} is only read: {why}"),
            CodecError::NoReport { param, why } => {
                write!(f, "{param} has no HID report of its own: {why}")
            }
            CodecError::Malformed(e) => write!(f, "the device sent a report we do not expect: {e}"),
        }
    }
}

impl std::error::Error for CodecError {}

/// Turns parameter reads and changes into reports and reports into values, for one model.
pub trait Codec: Send {
    /// The report that asks the device for `param`'s value.
    fn encode_query(&self, param: &ParamSpec) -> Result<Request, CodecError>;
    /// The report that sets `param` to `value` (already checked against the parameter's range).
    fn encode_set(&self, param: &ParamSpec, value: Value) -> Result<Request, CodecError>;
    /// What `report` (an Input report, id first) says about `param`.
    fn decode(&self, param: &ParamSpec, report: &[u8]) -> Result<Decoded, CodecError>;
    /// Every report shape this codec may send, from our own captures. The driver refuses any other
    /// report before it reaches the transport ([`check_allowed`](crate::forbidden::check_allowed)).
    fn allowed(&self) -> &'static [AllowedReport];
    /// How long the device needs after a change of `param` before a read shows it. Default: none.
    fn settle(&self, _param: &ParamSpec) -> Duration {
        Duration::ZERO
    }
    /// Parameters that change on the device without a word from it, so the service must ask again
    /// now and then to notice (D16). Default: none; the service then never asks on its own.
    fn watched(&self) -> &'static [&'static str] {
        &[]
    }
    /// Whether this codec can write `param` at all, and if not, why. A parameter that is not a HID
    /// report (gain is a USB audio control) or is only ever read has no write path here, however
    /// verified it is. Default: when it has a query, it has a write.
    fn write_path(&self, param: &ParamSpec) -> Result<(), CodecError> {
        self.encode_query(param).map(|_| ())
    }
    /// The value a write of `value` really puts on the device: the codec may only be able to send
    /// a nearby value (a position on a grid). The service compares and reports this one. Default:
    /// `value` itself.
    fn quantize(&self, _param: &ParamSpec, value: Value) -> Value {
        value
    }
}
