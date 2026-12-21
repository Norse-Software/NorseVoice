//! The RØDE Wireless Micro driver (USB receiver `19f7:006a`): the hidraw transport plus
//! [`WirelessMicroCodec`], as the RustGuard feature `driver.wireless-micro`.
//!
//! Every byte here comes from our own captures of RØDE Central 2.0.111 with receiver and
//! transmitters on firmware 2.3.1, taken on 12 Dec 2026 (our Wireless Micro protocol notes,
//! sessions B1–B4, D1, E1, F1). Nothing else is sent: [`ALLOWED`] lists every report shape, and the
//! driver refuses any other before it reaches the device.
//!
//! * Commands are Output report `0x09` (36 bytes after the id): `09 <cmd> <a> <b> 00 …`. The
//!   answer is Input report `0x0a`: `0a <cmd> <status> <value> 00 …`, status `0x41` accepted,
//!   `0x4e` refused. A set is answered without a value.
//! * Output gain: query `09 3e 01`, set `09 3e 00 <v>`. Channels: query `09 14 01`, set
//!   `09 14 00 <v>`. Noise reduction of transmitter n: set `09 51 <n> <v>`.
//! * Transmitter status: Output report `0x01` (16 bytes) `01 55 <n>`, answered by Input report
//!   `0x02` with the transmitter's noise reduction in byte 12, or `02 55 41 00 00 00 00 ff …` when
//!   the transmitter is not connected. The answer does not name the transmitter, so it belongs to
//!   the one query that is waiting (the driver sends one report at a time).
//!
//! The device keeps these settings itself: Central sends no other report after a change, and every
//! value survived unplugging the receiver (session E1). So no save command exists here, and none
//! may be added (D13).

use crate::codec::{Codec, CodecError, Decoded, Request};
use crate::forbidden::{AllowedReport, AllowedValue};
use crate::hid::HidDriver;
use crate::hidraw::{Hidraw, HidrawNode};
use crate::models::WIRELESS_MICRO;
use crate::{Driver, DriverInfo};
use norse_rustguard::Feature;
use nv_core::{ParamSpec, Value};
use std::time::Duration;

/// The RustGuard feature of this driver.
pub const FEATURE: &str = "driver.wireless-micro";

/// The driver's entry in [`DRIVERS`](crate::DRIVERS).
pub static INFO: DriverInfo = DriverInfo {
    model: &WIRELESS_MICRO,
    feature: FEATURE,
    explain: "Talks to a connected Wireless Micro receiver over its HID control interface",
    connect,
    watched: WATCHED,
    write_path: |p| WirelessMicroCodec.write_path(p).map_err(|e| e.to_string()),
    // Its settings are all HID reports.
    audio_controls: &[],
};

/// The transmitters' status, read once a second while a receiver is bound (D16).
const WATCHED: &[&str] = &["tx1.noise", "tx2.noise"];

/// Command report: id `0x09`, 36 bytes after the id.
const CMD: u8 = 0x09;
const CMD_LEN: usize = 37;
/// Its answer.
const CMD_REPLY: u8 = 0x0a;
/// Transmitter status query: id `0x01`, 16 bytes after the id.
const TX: u8 = 0x01;
const TX_LEN: usize = 17;
/// Its answer.
const TX_REPLY: u8 = 0x02;
const TX_STATUS: u8 = 0x55;
const TX_NOISE_BYTE: usize = 12;

const OUTPUT_GAIN: u8 = 0x3e;
const ROUTING: u8 = 0x14;
const NOISE: u8 = 0x51;

const QUERY: u8 = 0x01;
const SET: u8 = 0x00;
const ACCEPTED: u8 = 0x41;
const REFUSED: u8 = 0x4e;

/// Wire value per choice, in the order of the model's choices.
/// Output level: Low, Medium ("Mid" in Central), High.
const GAIN_WIRE: [u8; 3] = [0x0a, 0x0e, 0x10];
/// Noise reduction: Off, Low, High.
const NOISE_WIRE: [u8; 3] = [0x00, 0x03, 0x06];
/// Channels: Merged, Split.
const ROUTING_WIRE: [u8; 2] = [0x01, 0x00];

/// After a noise reduction change the receiver showed the new value within 82 ms (session B3).
const TX_SETTLE: Duration = Duration::from_millis(150);

/// Every report this driver may send.
pub static ALLOWED: [AllowedReport; 8] = [
    AllowedReport {
        prefix: &[CMD, OUTPUT_GAIN, QUERY],
        value: AllowedValue::None,
        len: CMD_LEN,
    },
    AllowedReport {
        prefix: &[CMD, OUTPUT_GAIN, SET],
        value: AllowedValue::Byte(&GAIN_WIRE),
        len: CMD_LEN,
    },
    AllowedReport {
        prefix: &[CMD, ROUTING, QUERY],
        value: AllowedValue::None,
        len: CMD_LEN,
    },
    AllowedReport {
        prefix: &[CMD, ROUTING, SET],
        value: AllowedValue::Byte(&ROUTING_WIRE),
        len: CMD_LEN,
    },
    AllowedReport {
        prefix: &[CMD, NOISE, 1],
        value: AllowedValue::Byte(&NOISE_WIRE),
        len: CMD_LEN,
    },
    AllowedReport {
        prefix: &[CMD, NOISE, 2],
        value: AllowedValue::Byte(&NOISE_WIRE),
        len: CMD_LEN,
    },
    AllowedReport {
        prefix: &[TX, TX_STATUS, 1],
        value: AllowedValue::None,
        len: TX_LEN,
    },
    AllowedReport {
        prefix: &[TX, TX_STATUS, 2],
        value: AllowedValue::None,
        len: TX_LEN,
    },
];

/// Which parameter, on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wire {
    Gain,
    Routing,
    /// Noise reduction of transmitter 1 or 2.
    Noise(u8),
}

fn wire(param: &ParamSpec) -> Result<Wire, CodecError> {
    match param.id {
        "output.level" => Ok(Wire::Gain),
        "routing" => Ok(Wire::Routing),
        "tx1.noise" => Ok(Wire::Noise(1)),
        "tx2.noise" => Ok(Wire::Noise(2)),
        _ => Err(CodecError::NotCaptured { param: param.id }),
    }
}

fn table(w: Wire) -> &'static [u8] {
    match w {
        Wire::Gain => &GAIN_WIRE,
        Wire::Routing => &ROUTING_WIRE,
        Wire::Noise(_) => &NOISE_WIRE,
    }
}

fn report(len: usize, head: &[u8]) -> Vec<u8> {
    let mut r = vec![0u8; len];
    r[..head.len()].copy_from_slice(head);
    r
}

/// The choice whose wire value is `v`.
fn choice(w: Wire, v: u8) -> Result<Value, CodecError> {
    table(w)
        .iter()
        .position(|x| *x == v)
        .map(|i| Value::Choice(i as u8))
        .ok_or_else(|| CodecError::Malformed(format!("value {v:#04x} is not one we have seen")))
}

/// The Wireless Micro wire format, firmware 2.3.1.
#[derive(Clone, Copy, Debug, Default)]
pub struct WirelessMicroCodec;

impl Codec for WirelessMicroCodec {
    fn encode_query(&self, param: &ParamSpec) -> Result<Request, CodecError> {
        let report = match wire(param)? {
            Wire::Gain => report(CMD_LEN, &[CMD, OUTPUT_GAIN, QUERY]),
            Wire::Routing => report(CMD_LEN, &[CMD, ROUTING, QUERY]),
            Wire::Noise(n) => report(TX_LEN, &[TX, TX_STATUS, n]),
        };
        Ok(Request {
            report,
            await_reply: true,
        })
    }

    fn encode_set(&self, param: &ParamSpec, value: Value) -> Result<Request, CodecError> {
        let w = wire(param)?;
        let Value::Choice(i) = value else {
            return Err(CodecError::Value(format!("{value} is not a choice")));
        };
        let v = *table(w)
            .get(usize::from(i))
            .ok_or_else(|| CodecError::Value(format!("choice {i} does not exist")))?;
        let report = match w {
            Wire::Gain => report(CMD_LEN, &[CMD, OUTPUT_GAIN, SET, v]),
            Wire::Routing => report(CMD_LEN, &[CMD, ROUTING, SET, v]),
            Wire::Noise(n) => report(CMD_LEN, &[CMD, NOISE, n, v]),
        };
        Ok(Request {
            report,
            await_reply: true,
        })
    }

    fn decode(&self, param: &ParamSpec, r: &[u8]) -> Result<Decoded, CodecError> {
        let w = wire(param)?;
        match (w, r) {
            (Wire::Noise(n), [TX_REPLY, TX_STATUS, status, rest @ ..]) => {
                if *status == REFUSED {
                    return Ok(Decoded::Refused(format!(
                        "the receiver refused the status query for transmitter {n}"
                    )));
                }
                if *status != ACCEPTED || rest.len() < TX_NOISE_BYTE - 2 {
                    return Err(CodecError::Malformed(format!("{r:02x?}")));
                }
                // Not connected (in the case, switched off): `02 55 41 00 00 00 00 ff`.
                if rest[0] == 0 && rest[4] == 0xff {
                    return Ok(Decoded::Refused(format!(
                        "transmitter {n} is not connected (in its case or out of range)"
                    )));
                }
                choice(w, r[TX_NOISE_BYTE]).map(Decoded::Value)
            }
            (Wire::Noise(_), [CMD_REPLY, NOISE, status, ..]) => match *status {
                ACCEPTED => Ok(Decoded::Ack),
                REFUSED => Ok(Decoded::Refused(
                    "the receiver refused the change (is the transmitter connected?)".into(),
                )),
                _ => Err(CodecError::Malformed(format!("{r:02x?}"))),
            },
            (Wire::Gain | Wire::Routing, [CMD_REPLY, cmd, status, v, ..])
                if *cmd
                    == if w == Wire::Gain {
                        OUTPUT_GAIN
                    } else {
                        ROUTING
                    } =>
            {
                match *status {
                    REFUSED => Ok(Decoded::Refused("the receiver refused the request".into())),
                    // A set is answered without a value; 0 is no output gain, so it is that answer.
                    ACCEPTED if w == Wire::Gain && *v == 0 => Ok(Decoded::Ack),
                    // For channels 0 is Split: a set's answer reads as a value, which a write
                    // accepts as well, and the read-back that follows checks it.
                    ACCEPTED => choice(w, *v).map(Decoded::Value),
                    _ => Err(CodecError::Malformed(format!("{r:02x?}"))),
                }
            }
            _ => Ok(Decoded::NotMine),
        }
    }

    fn allowed(&self) -> &'static [AllowedReport] {
        &ALLOWED
    }

    /// The receiver never says when a transmitter is taken from its case, connects, or goes out
    /// of range: Central asks twice a second, and so must we (D16). Only the status query, which
    /// is a read.
    fn watched(&self) -> &'static [&'static str] {
        WATCHED
    }

    fn settle(&self, param: &ParamSpec) -> Duration {
        match wire(param) {
            Ok(Wire::Noise(_)) => TX_SETTLE,
            _ => Duration::ZERO,
        }
    }
}

/// A Wireless Micro driver on `node`. Opens nothing until the first read or write.
pub fn connect(node: &HidrawNode, firmware: Option<String>, feature: Feature) -> Box<dyn Driver> {
    Box::new(HidDriver::new(
        &WIRELESS_MICRO,
        firmware,
        Hidraw::new(node),
        WirelessMicroCodec,
        feature,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forbidden::check_allowed;
    use crate::transport::{CheckedReport, HidTransport, TransportError};
    use crate::{Device, DeviceError};
    use norse_rustguard::GuardBuilder;
    use norse_rustguard::testkit::FakeSystem;
    use nv_guard::Sentinel;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    fn p(id: &str) -> &'static ParamSpec {
        WIRELESS_MICRO.param(id).unwrap()
    }

    /// A report as the captures show it: `head`, then zeros up to `len`.
    fn r(len: usize, head: &[u8]) -> Vec<u8> {
        report(len, head)
    }

    /// Byte for byte what Central sent in our captures (B1, B2, B3, B4, F1; D1 and E1 for queries).
    #[test]
    fn encodes_exactly_what_central_sent() {
        let c = WirelessMicroCodec;
        let set = |id, v| c.encode_set(p(id), Value::Choice(v)).unwrap().report;
        // B1/F1: Low, High, Mid.
        assert_eq!(set("output.level", 0), r(37, &[0x09, 0x3e, 0x00, 0x0a]));
        assert_eq!(set("output.level", 2), r(37, &[0x09, 0x3e, 0x00, 0x10]));
        assert_eq!(set("output.level", 1), r(37, &[0x09, 0x3e, 0x00, 0x0e]));
        // B2: TX1 Low, High, Off. B3: TX2 the same.
        assert_eq!(set("tx1.noise", 1), r(37, &[0x09, 0x51, 0x01, 0x03]));
        assert_eq!(set("tx1.noise", 2), r(37, &[0x09, 0x51, 0x01, 0x06]));
        assert_eq!(set("tx1.noise", 0), r(37, &[0x09, 0x51, 0x01, 0x00]));
        assert_eq!(set("tx2.noise", 2), r(37, &[0x09, 0x51, 0x02, 0x06]));
        // B4: Split, then Merged.
        assert_eq!(set("routing", 1), r(37, &[0x09, 0x14, 0x00, 0x00]));
        assert_eq!(set("routing", 0), r(37, &[0x09, 0x14, 0x00, 0x01]));

        let query = |id| c.encode_query(p(id)).unwrap().report;
        assert_eq!(query("output.level"), r(37, &[0x09, 0x3e, 0x01]));
        assert_eq!(query("routing"), r(37, &[0x09, 0x14, 0x01]));
        assert_eq!(query("tx1.noise"), r(17, &[0x01, 0x55, 0x01]));
        assert_eq!(query("tx2.noise"), r(17, &[0x01, 0x55, 0x02]));
    }

    #[test]
    fn everything_it_can_encode_is_on_its_allow_list_and_passes_the_block_list() {
        let c = WirelessMicroCodec;
        let mut n = 0;
        for param in WIRELESS_MICRO.params {
            let mut reports = vec![c.encode_query(param).unwrap().report];
            for i in 0..param.choices.len() {
                reports.push(c.encode_set(param, Value::Choice(i as u8)).unwrap().report);
            }
            for report in reports {
                CheckedReport::new(report.clone()).unwrap();
                check_allowed(c.allowed(), &report).unwrap();
                n += 1;
            }
        }
        assert_eq!(n, 4 + 3 + 3 + 3 + 2);
        assert!(c.encode_set(p("output.level"), Value::Choice(3)).is_err());
        assert!(c.encode_set(p("routing"), Value::Bool(true)).is_err());
    }

    #[test]
    fn the_large_reports_and_the_commands_central_never_needed_are_refused() {
        // 0x05, 0x07 and 0x41 are large output reports Central never used (firmware-sized).
        for id in [0x05u8, 0x07, 0x41, 0x03, 0x0d, 0x0f] {
            assert!(check_allowed(&ALLOWED, &r(37, &[id])).is_err(), "{id:#04x}");
        }
        // The time stamps Central sends and the receiver refuses, and the unknown 0x3d poll.
        for cmd in [0x01u8, 0x0d, 0x0e, 0x3d] {
            assert!(check_allowed(&ALLOWED, &r(37, &[0x09, cmd, 0x01])).is_err());
        }
        // A transmitter that does not exist, a value never seen.
        assert!(check_allowed(&ALLOWED, &r(37, &[0x09, 0x51, 0x03, 0x00])).is_err());
        assert!(check_allowed(&ALLOWED, &r(37, &[0x09, 0x3e, 0x00, 0x0b])).is_err());
        crate::forbidden::check_list(&ALLOWED).unwrap();
    }

    /// The receiver's own HID report descriptor (153 bytes, from capture A0; no serial number in
    /// it). Everything the driver may send must be an output report the device itself declares,
    /// and the interface is found by its vendor usage page.
    const RX_DESCRIPTOR: [u8; 153] = [
        0x06, 0x00, 0xff, 0x09, 0x01, 0xa1, 0x01, 0x75, 0x08, 0x15, 0x00, 0x25, 0xff, 0x09, 0x02,
        0x85, 0x01, 0x95, 0x10, 0x91, 0x02, 0x09, 0x03, 0x85, 0x02, 0x95, 0x10, 0x81, 0x02, 0x09,
        0x04, 0x85, 0x03, 0x95, 0x10, 0x91, 0x02, 0x09, 0x05, 0x85, 0x04, 0x95, 0x0c, 0x81, 0x02,
        0x09, 0x06, 0x85, 0x05, 0x96, 0x30, 0x04, 0x91, 0x02, 0x09, 0x07, 0x85, 0x06, 0x95, 0x3c,
        0x81, 0x02, 0x09, 0x08, 0x85, 0x07, 0x96, 0x00, 0x06, 0x91, 0x02, 0x09, 0x09, 0x85, 0x08,
        0x95, 0x08, 0x81, 0x02, 0x09, 0x0a, 0x85, 0x09, 0x95, 0x24, 0x91, 0x02, 0x09, 0x0b, 0x85,
        0x0a, 0x95, 0x24, 0x81, 0x02, 0x09, 0x0c, 0x85, 0x0b, 0x95, 0x3c, 0x81, 0x02, 0x09, 0x0e,
        0x85, 0x0d, 0x95, 0x3f, 0x91, 0x02, 0x09, 0x0f, 0x85, 0x0e, 0x95, 0x3f, 0x81, 0x02, 0x09,
        0x10, 0x85, 0x0f, 0x95, 0x10, 0x91, 0x02, 0x09, 0x11, 0x85, 0x10, 0x95, 0x10, 0x81, 0x02,
        0x09, 0x12, 0x85, 0x41, 0x96, 0xe0, 0x07, 0x91, 0x02, 0x09, 0x13, 0x85, 0x55, 0x95, 0x08,
        0x81, 0x02, 0xc0,
    ];

    #[test]
    fn everything_allowed_fits_the_receivers_own_descriptor() {
        use crate::descriptor::{ReportDescriptor, ReportKind};
        let d = ReportDescriptor::parse(&RX_DESCRIPTOR).unwrap();
        assert!(d.has_vendor_page());
        for a in &ALLOWED {
            let id = a.prefix[0];
            assert_eq!(d.len(ReportKind::Output, id), Some(a.len - 1), "{id:#04x}");
        }
        assert_eq!(d.len(ReportKind::Input, CMD_REPLY), Some(36));
        assert_eq!(d.len(ReportKind::Input, TX_REPLY), Some(16));
        // The large output reports exist on the device, which is why the allow list matters.
        for id in [0x05u8, 0x07, 0x41] {
            assert!(d.len(ReportKind::Output, id).unwrap() > 1000, "{id:#04x}");
        }
    }

    /// The device's answers, byte for byte from the captures.
    #[test]
    fn decodes_what_the_receiver_answered() {
        let c = WirelessMicroCodec;
        let d = |id, rep: &[u8]| c.decode(p(id), rep).unwrap();
        // D1 and E1: High, Split.
        assert_eq!(
            d("output.level", &r(37, &[0x0a, 0x3e, 0x41, 0x10])),
            Decoded::Value(Value::Choice(2))
        );
        assert_eq!(
            d("routing", &r(37, &[0x0a, 0x14, 0x41, 0x00])),
            Decoded::Value(Value::Choice(1))
        );
        // A1: Merged.
        assert_eq!(
            d("routing", &r(37, &[0x0a, 0x14, 0x41, 0x01])),
            Decoded::Value(Value::Choice(0))
        );
        // B1: the answer to a set has no value.
        assert_eq!(d("output.level", &r(37, &[0x0a, 0x3e, 0x41])), Decoded::Ack);
        assert_eq!(d("tx1.noise", &r(37, &[0x0a, 0x51, 0x41])), Decoded::Ack);
        // D1: TX1 High, TX2 Low.
        let tx = |noise: u8| {
            r(
                17,
                &[
                    0x02, 0x55, 0x41, 0x31, 0x02, 0, 0, 0, 0x23, 0x64, 0x61, 0, noise,
                ],
            )
        };
        assert_eq!(d("tx1.noise", &tx(0x06)), Decoded::Value(Value::Choice(2)));
        assert_eq!(d("tx2.noise", &tx(0x03)), Decoded::Value(Value::Choice(1)));
        // C1/C2: a transmitter in its case.
        assert!(matches!(
            d("tx2.noise", &r(17, &[0x02, 0x55, 0x41, 0, 0, 0, 0, 0xff])),
            Decoded::Refused(_)
        ));
        // The refused time stamp and the answers to other commands are not ours.
        assert_eq!(
            d("output.level", &r(37, &[0x0a, 0x01, 0x4e])),
            Decoded::NotMine
        );
        assert_eq!(
            d("output.level", &r(37, &[0x0a, 0x14, 0x41, 0x01])),
            Decoded::NotMine
        );
        assert_eq!(d("routing", &tx(0x06)), Decoded::NotMine);
        assert!(matches!(
            d("output.level", &r(37, &[0x0a, 0x3e, 0x4e])),
            Decoded::Refused(_)
        ));
        // A value we never saw is an error, not a guess.
        assert!(
            c.decode(p("output.level"), &r(37, &[0x0a, 0x3e, 0x41, 0x0b]))
                .is_err()
        );
        assert!(c.decode(p("tx1.noise"), &tx(0x04)).is_err());
    }

    /// Answers like the receiver did in the captures, and remembers what it was sent.
    #[derive(Clone)]
    struct Receiver {
        state: Arc<Mutex<(u8, u8, [u8; 2])>>,
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
        pending: Arc<Mutex<VecDeque<Vec<u8>>>>,
    }

    impl Receiver {
        fn new() -> Self {
            Receiver {
                state: Arc::new(Mutex::new((0x0e, 0x01, [0, 0]))),
                sent: Arc::default(),
                pending: Arc::default(),
            }
        }
    }

    impl HidTransport for Receiver {
        fn send_output(&mut self, rep: &CheckedReport) -> Result<(), TransportError> {
            let b = rep.as_bytes().to_vec();
            self.sent.lock().unwrap().push(b.clone());
            let mut s = self.state.lock().unwrap();
            let answer = match (b[0], b[1], b[2]) {
                (0x09, 0x3e, 0x01) => r(37, &[0x0a, 0x3e, 0x41, s.0]),
                (0x09, 0x3e, 0x00) => {
                    s.0 = b[3];
                    r(37, &[0x0a, 0x3e, 0x41])
                }
                (0x09, 0x14, 0x01) => r(37, &[0x0a, 0x14, 0x41, s.1]),
                (0x09, 0x14, 0x00) => {
                    s.1 = b[3];
                    r(37, &[0x0a, 0x14, 0x41])
                }
                (0x09, 0x51, n) => {
                    s.2[usize::from(n - 1)] = b[3];
                    r(37, &[0x0a, 0x51, 0x41])
                }
                (0x01, 0x55, n) => {
                    let mut a = r(17, &[0x02, 0x55, 0x41, 0x31, 0x02, 0, 0, 0, 0x23, 0x64]);
                    a[12] = s.2[usize::from(n - 1)];
                    a
                }
                _ => return Err(TransportError::Io("unexpected report".into())),
            };
            self.pending.lock().unwrap().push_back(answer);
            Ok(())
        }

        fn read_input(&mut self, _: Duration) -> Result<Vec<u8>, TransportError> {
            self.pending
                .lock()
                .unwrap()
                .pop_front()
                .ok_or(TransportError::Timeout)
        }
    }

    #[test]
    fn behind_the_safety_layer_every_setting_writes_and_reads_back() {
        let fake = FakeSystem::new();
        let guard = GuardBuilder::new("nv-wireless-micro-test")
            .testkit(&fake)
            .start_detached();
        let feature = crate::hid::register_feature(&guard, FEATURE, INFO.explain);
        let sentinel = Sentinel::new(guard.clone());
        sentinel.connected(&WIRELESS_MICRO);
        let rx = Receiver::new();
        let driver = HidDriver::new(
            &WIRELESS_MICRO,
            Some("2.3.1".into()),
            rx.clone(),
            WirelessMicroCodec,
            feature,
        );
        let mut dev = Device::new(Box::new(driver));
        assert_eq!(
            dev.read(&sentinel, "output.level").unwrap(),
            Value::Choice(1)
        );
        for (id, v) in [
            ("output.level", 2),
            ("routing", 1),
            ("tx1.noise", 2),
            ("tx2.noise", 1),
        ] {
            assert_eq!(
                dev.write(&sentinel, id, Value::Choice(v)).unwrap(),
                Value::Choice(v),
                "{id}"
            );
        }
        assert_eq!(*rx.state.lock().unwrap(), (0x10, 0x00, [0x06, 0x03]));
        // Every report that reached the "device" is on the allow list.
        for b in rx.sent.lock().unwrap().iter() {
            check_allowed(&ALLOWED, b).unwrap();
        }
    }

    #[test]
    fn other_firmware_is_refused_before_anything_is_sent() {
        let fake = FakeSystem::new();
        let guard = GuardBuilder::new("nv-wireless-micro-fw-test")
            .testkit(&fake)
            .start_detached();
        let feature = crate::hid::register_feature(&guard, FEATURE, INFO.explain);
        let sentinel = Sentinel::new(guard.clone());
        sentinel.connected(&WIRELESS_MICRO);
        let rx = Receiver::new();
        for fw in ["2.2.0", "2.3.2"] {
            let driver = HidDriver::new(
                &WIRELESS_MICRO,
                Some(fw.into()),
                rx.clone(),
                WirelessMicroCodec,
                feature.clone(),
            );
            let mut dev = Device::new(Box::new(driver));
            assert!(matches!(
                dev.read(&sentinel, "routing"),
                Err(DeviceError::FirmwareNotVerified(_))
            ));
            assert!(matches!(
                dev.write(&sentinel, "routing", Value::Choice(1)),
                Err(DeviceError::FirmwareNotVerified(_))
            ));
        }
        assert!(rx.sent.lock().unwrap().is_empty());
    }
}
