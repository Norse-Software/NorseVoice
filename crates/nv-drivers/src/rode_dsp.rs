//! The RØDE DSP HID protocol family, shared by the PodMic USB (firmware 1.1.9) and the NT-USB+
//! (firmware 1.0.9): the grammar of the reports only. Which settings a model has, and which values
//! it may send, are in each model's own codec ([`podmic_usb`](crate::podmic_usb),
//! [`nt_usb_plus`](crate::nt_usb_plus)).
//!
//! Everything here is from our own captures (19–20 Dec 2026; chapter 1 of
//! our PodMic USB protocol notes and our NT-USB+ protocol notes):
//!
//! * Two report pairs on the HID control interface:
//!   * blocks: Output report 4, `04 BB OP PP v…`, answered by Input report 3, `03 BB 41 v…`;
//!   * keys: Output report 8, `08 KK OP v`, answered by Input report 7, `07 KK 41 v`. Key `0x0c`
//!     has a sub-index: `08 0c OP ii v`, answered `07 0c 41 ii v`.
//! * OP: report 4 has `02` write and `03` read; report 8 has `00` write and `01` read.
//! * Every answer has `41` at byte 2 and repeats the block or key, but **not the parameter**.
//!   A write is answered with zeros after the `41`; on key `0x0c` that answer does not repeat the
//!   sub-index either (`07 0c 41 00 …`).
//! * Reports are as long as the device's own report descriptor says: 28 bytes after the report id
//!   for reports 3 and 4, 27 for 7 and 8. RØDE Central leaves bytes of an earlier report after the
//!   value; we always send zeros there.
//!
//! **One question at a time.** Since an answer does not say which parameter it is about, two
//! questions out at once could swap their answers. A codec of this family is only ever run by
//! [`HidDriver`](crate::hid::HidDriver): an exchange takes `&mut self`, so there is never a
//! second question while one is out, the input queue is emptied before each question, and after a
//! question that went unanswered the next one waits until the device has been quiet for
//! [`LATE_REPLY_GRACE`](crate::hid::LATE_REPLY_GRACE) reply timeouts. So a late answer is never
//! read as the answer to the next question (tested below with a device that answers late).
//!
//! Reports 2 and 6 exist in the descriptor and are never sent ([`forbidden`](crate::forbidden)).

use crate::codec::{CodecError, Decoded};
use nv_core::Value;

/// Output report: a question about, or a change of, a parameter of a DSP block.
pub const BLOCK_OUT: u8 = 0x04;
/// Input report: the answer to [`BLOCK_OUT`].
pub const BLOCK_IN: u8 = 0x03;
/// Output report: a question about, or a change of, a key.
pub const KEY_OUT: u8 = 0x08;
/// Input report: the answer to [`KEY_OUT`].
pub const KEY_IN: u8 = 0x07;
/// Byte 2 of every answer.
pub const ANSWERED: u8 = 0x41;
/// OP of report 4: write.
pub const BLOCK_WRITE: u8 = 0x02;
/// OP of report 4: read.
pub const BLOCK_READ: u8 = 0x03;
/// OP of report 8: write.
pub const KEY_WRITE: u8 = 0x00;
/// OP of report 8: read.
pub const KEY_READ: u8 = 0x01;
/// The key with a sub-index (the PodMic USB's Basic tone controls).
pub const SUB_KEY: u8 = 0x0c;
/// Sub-indices of [`SUB_KEY`] seen in our captures: 0, 1 and 2.
pub const SUB_INDICES: u8 = 3;
/// Length of reports 3 and 4, report id included (the descriptor declares 28 bytes after the id).
pub const BLOCK_REPORT_LEN: usize = 29;
/// Length of reports 7 and 8, report id included (27 bytes after the id).
pub const KEY_REPORT_LEN: usize = 28;

/// The width in bytes of each block parameter's value, `BLOCK_WIDTHS[block][param]`: block 0
/// compressor, 1 noise gate, 2 exciter, 3 bass. Every parameter both microphones' Central read.
pub const BLOCK_WIDTHS: [&[usize]; 4] = [
    &[1, 4, 1, 4, 4, 4],
    &[1, 4, 4, 4, 4, 4, 4],
    &[1, 5, 9, 1],
    &[1, 5, 1],
];

/// Where a value lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Addr {
    /// Parameter `param` of DSP block `block` (report 4).
    Block {
        /// The block, 0 to 3.
        block: u8,
        /// The parameter within the block.
        param: u8,
    },
    /// A key (report 8), other than [`SUB_KEY`].
    Key(u8),
    /// Sub-index `ii` of [`SUB_KEY`].
    Sub(u8),
}

/// What an answer says about the address asked about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    /// The value bytes, exactly as wide as the address's value. A write is answered with zeros.
    Value(&'a [u8]),
    /// The answer to a write on [`SUB_KEY`]: zeros, without the sub-index.
    SubWritten,
    /// An answer about another block, key or sub-index, or another report.
    NotMine,
}

impl Addr {
    /// A block parameter.
    pub const fn block(block: u8, param: u8) -> Addr {
        Addr::Block { block, param }
    }

    /// The width of the value in bytes, or `None` for an address outside the family's map.
    pub fn width(self) -> Option<usize> {
        match self {
            Addr::Block { block, param } => BLOCK_WIDTHS
                .get(usize::from(block))?
                .get(usize::from(param))
                .copied(),
            Addr::Key(k) => (k != SUB_KEY).then_some(1),
            Addr::Sub(i) => (i < SUB_INDICES).then_some(1),
        }
    }

    /// The output report id and length, and the input report id of the answer.
    const fn reports(self) -> (u8, usize, u8) {
        match self {
            Addr::Block { .. } => (BLOCK_OUT, BLOCK_REPORT_LEN, BLOCK_IN),
            Addr::Key(_) | Addr::Sub(_) => (KEY_OUT, KEY_REPORT_LEN, KEY_IN),
        }
    }

    /// The bytes before the value: report id, block or key, OP, and the parameter or sub-index.
    fn head(self, write: bool) -> Vec<u8> {
        match self {
            Addr::Block { block, param } => {
                let op = if write { BLOCK_WRITE } else { BLOCK_READ };
                vec![BLOCK_OUT, block, op, param]
            }
            Addr::Key(k) => vec![KEY_OUT, k, if write { KEY_WRITE } else { KEY_READ }],
            Addr::Sub(i) => vec![
                KEY_OUT,
                SUB_KEY,
                if write { KEY_WRITE } else { KEY_READ },
                i,
            ],
        }
    }

    fn checked_width(self) -> Result<usize, CodecError> {
        self.width().ok_or_else(|| {
            CodecError::Value(format!("{self:?} is not an address of this protocol"))
        })
    }

    /// The question about this address: the full report, zeros after the address.
    pub fn query(self) -> Result<Vec<u8>, CodecError> {
        self.checked_width()?;
        let mut r = self.head(false);
        r.resize(self.reports().1, 0);
        Ok(r)
    }

    /// The change of this address to `value` (exactly as wide as the address's value): the full
    /// report, zeros after the value.
    pub fn set(self, value: &[u8]) -> Result<Vec<u8>, CodecError> {
        let width = self.checked_width()?;
        if value.len() != width {
            return Err(CodecError::Value(format!(
                "{self:?} takes {width} bytes, not {}",
                value.len()
            )));
        }
        let mut r = self.head(true);
        r.extend_from_slice(value);
        r.resize(self.reports().1, 0);
        Ok(r)
    }

    /// What `report` (an Input report, id first) says about this address. Checks the report id,
    /// the length, the block or key, the `41`, the sub-index, and that every byte after the value
    /// is zero; the device has never sent anything else.
    pub fn reply(self, report: &[u8]) -> Result<Reply<'_>, CodecError> {
        let (_, len, answer) = self.reports();
        let width = self.checked_width()?;
        match report.first() {
            None => return Err(CodecError::Malformed("an empty report".into())),
            Some(id) if *id != answer => return Ok(Reply::NotMine),
            Some(_) => {}
        }
        if report.len() != len {
            return Err(CodecError::Malformed(format!(
                "report {answer:#04x} of {} bytes, not {len}: {report:02x?}",
                report.len()
            )));
        }
        let which = match self {
            Addr::Block { block, .. } => block,
            Addr::Key(k) => k,
            Addr::Sub(_) => SUB_KEY,
        };
        if report[1] != which {
            return Ok(Reply::NotMine);
        }
        if report[2] != ANSWERED {
            return Err(CodecError::Malformed(format!(
                "an answer without {ANSWERED:#04x} at byte 2: {report:02x?}"
            )));
        }
        let start = match self {
            Addr::Sub(i) => {
                if report[3..].iter().all(|b| *b == 0) && i != 0 {
                    // A write on the sub-key is answered without the sub-index (sub-index 0
                    // reads the same as a written 0, which is the same answer anyway).
                    return Ok(Reply::SubWritten);
                }
                if report[3] != i {
                    return Ok(Reply::NotMine);
                }
                4
            }
            _ => 3,
        };
        let (value, rest) = report[start..].split_at(width);
        if rest.iter().any(|b| *b != 0) {
            return Err(CodecError::Malformed(format!(
                "bytes after the value: {report:02x?}"
            )));
        }
        Ok(Reply::Value(value))
    }
}

/// A switch: `00` off, `01` on. Anything else is a value our captures have not shown.
pub fn toggle(what: &str, value: &[u8]) -> Decoded {
    match value {
        [0] => Decoded::Value(Value::Bool(false)),
        [1] => Decoded::Value(Value::Bool(true)),
        _ => unknown(what, value),
    }
}

/// The byte of a switch.
pub fn toggle_byte(param: &str, value: Value) -> Result<u8, CodecError> {
    match value {
        Value::Bool(on) => Ok(u8::from(on)),
        other => Err(CodecError::Value(format!(
            "{param} is on or off, not {other}"
        ))),
    }
}

/// The answer for a value our own captures have not shown: never a guess.
pub fn unknown(what: &str, value: &[u8]) -> Decoded {
    Decoded::Unknown(format!(
        "the device reported {what} as {value:02x?}, a value our own USB captures have not \
         shown; Norse Voice does not guess what it means"
    ))
}

/// `x` rounded to `decimals` decimals, as RØDE Central shows it.
pub fn round_to(x: f64, decimals: i32) -> f64 {
    let scale = 10f64.powi(decimals);
    let r = (x * scale).round() / scale;
    // No minus zero: Central shows 0.
    if r == 0.0 { 0.0 } else { r }
}

/// `x` in hundredths (Central shows at most two decimals), for comparing shown values.
pub fn hundredths(x: f64) -> i64 {
    (x * 100.0).round() as i64
}

/// A number for [`Value::Number`].
pub fn number(x: f64) -> Value {
    Value::Number(x as f32)
}

/// The number in `value`, or an error naming `param`.
pub fn number_of(param: &str, value: Value) -> Result<f64, CodecError> {
    match value {
        Value::Number(n) if n.is_finite() => Ok(f64::from(n)),
        other => Err(CodecError::Value(format!(
            "{param} is a number, not {other}"
        ))),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::descriptor::{ReportDescriptor, ReportKind};
    use crate::transport::{CheckedReport, HidTransport, TransportError};
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// The HID report descriptor of interface 3, 78 bytes, from our own captures: byte for byte
    /// the same on the PodMic USB 1.1.9 and the NT-USB+ 1.0.9 (seven captures, W1 and W2 of both;
    /// no serial number in it).
    pub(crate) const DESCRIPTOR: [u8; 78] = [
        0x06, 0x00, 0xff, 0x09, 0x01, 0xa1, 0x01, 0x75, 0x08, 0x15, 0x00, 0x25, 0xff, 0x09, 0x02,
        0x85, 0x01, 0x95, 0x09, 0x81, 0x02, 0x09, 0x03, 0x85, 0x02, 0x95, 0x09, 0x91, 0x02, 0x09,
        0x04, 0x85, 0x03, 0x95, 0x1c, 0x81, 0x02, 0x09, 0x05, 0x85, 0x04, 0x95, 0x1c, 0x91, 0x02,
        0x09, 0x06, 0x85, 0x05, 0x95, 0x0e, 0x81, 0x02, 0x09, 0x07, 0x85, 0x06, 0x95, 0x0e, 0x91,
        0x02, 0x09, 0x08, 0x85, 0x07, 0x95, 0x1b, 0x81, 0x02, 0x09, 0x09, 0x85, 0x08, 0x95, 0x1b,
        0x91, 0x02, 0xc0,
    ];

    /// Bytes from a hex string with spaces (`"04 01 03 01"`).
    pub(crate) fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    /// `hex(s)`, zero-filled to the length of its report id (29 for 3 and 4, 28 for 7 and 8).
    pub(crate) fn full(s: &str) -> Vec<u8> {
        let mut r = hex(s);
        let len = match r[0] {
            BLOCK_OUT | BLOCK_IN => BLOCK_REPORT_LEN,
            KEY_OUT | KEY_IN => KEY_REPORT_LEN,
            other => panic!("report {other:#04x} is not of this family"),
        };
        assert!(r.len() <= len, "{s}");
        r.resize(len, 0);
        r
    }

    /// A made-up device of this family, for driver tests: it keeps a value per address, answers a
    /// read with it and a write with zeros, exactly in the shape of our captures, each answer
    /// `delay` after its question (never before an earlier answer). Real time, no polling.
    #[derive(Clone, Default)]
    pub(crate) struct DspDevice(Arc<Mutex<Dsp>>);

    #[derive(Default)]
    pub(crate) struct Dsp {
        /// The value bytes per address.
        pub values: HashMap<Addr, Vec<u8>>,
        /// How long each next answer takes.
        pub delays: VecDeque<Duration>,
        /// Answers on their way, and when each arrives.
        pub queue: VecDeque<(Instant, Vec<u8>)>,
        /// Every report that reached the device.
        pub sent: Vec<Vec<u8>>,
        /// How often the transport was asked to check a report.
        pub checked: usize,
    }

    impl DspDevice {
        pub(crate) fn with(values: &[(Addr, &[u8])], delays: &[Duration]) -> Self {
            let d = DspDevice::default();
            {
                let mut s = d.state();
                for (a, v) in values {
                    s.values.insert(*a, v.to_vec());
                }
                s.delays = delays.iter().copied().collect();
            }
            d
        }

        pub(crate) fn state(&self) -> std::sync::MutexGuard<'_, Dsp> {
            self.0.lock().unwrap()
        }

        fn answer(s: &mut Dsp, r: &[u8]) -> Vec<u8> {
            let (addr, write, value_at) = match r[0] {
                BLOCK_OUT => (Addr::block(r[1], r[3]), r[2] == BLOCK_WRITE, 4),
                _ if r[1] == SUB_KEY => (Addr::Sub(r[3]), r[2] == KEY_WRITE, 4),
                _ => (Addr::Key(r[1]), r[2] == KEY_WRITE, 3),
            };
            let width = addr.width().unwrap();
            let (id, len) = match addr {
                Addr::Block { .. } => (BLOCK_IN, BLOCK_REPORT_LEN),
                _ => (KEY_IN, KEY_REPORT_LEN),
            };
            let mut a = vec![id, r[1], ANSWERED];
            if write {
                s.values
                    .insert(addr, r[value_at..value_at + width].to_vec());
            } else {
                if let Addr::Sub(i) = addr {
                    a.push(i);
                }
                let v = s.values.get(&addr).cloned().unwrap_or(vec![0; width]);
                a.extend_from_slice(&v);
            }
            a.resize(len, 0);
            a
        }
    }

    impl HidTransport for DspDevice {
        fn check(&mut self, _: &CheckedReport) -> Result<(), TransportError> {
            self.state().checked += 1;
            Ok(())
        }

        fn send_output(&mut self, r: &CheckedReport) -> Result<(), TransportError> {
            let mut s = self.state();
            let bytes = r.as_bytes().to_vec();
            let answer = Self::answer(&mut s, &bytes);
            s.sent.push(bytes);
            let delay = s.delays.pop_front().unwrap_or_default();
            let after = s.queue.back().map_or(Instant::now(), |(t, _)| *t);
            s.queue
                .push_back(((Instant::now() + delay).max(after), answer));
            Ok(())
        }

        fn read_input(&mut self, timeout: Duration) -> Result<Vec<u8>, TransportError> {
            let end = Instant::now() + timeout;
            let next = self.state().queue.front().map(|(t, _)| *t);
            match next {
                Some(at) if at <= end => {
                    std::thread::sleep(at.saturating_duration_since(Instant::now()));
                    Ok(self.state().queue.pop_front().unwrap().1)
                }
                _ => {
                    std::thread::sleep(timeout);
                    Err(TransportError::Timeout)
                }
            }
        }
    }

    #[test]
    fn report_lengths_are_the_devices_own() {
        let d = ReportDescriptor::parse(&DESCRIPTOR).unwrap();
        assert!(d.has_vendor_page());
        assert_eq!(
            d.len(ReportKind::Output, BLOCK_OUT),
            Some(BLOCK_REPORT_LEN - 1)
        );
        assert_eq!(
            d.len(ReportKind::Input, BLOCK_IN),
            Some(BLOCK_REPORT_LEN - 1)
        );
        assert_eq!(d.len(ReportKind::Output, KEY_OUT), Some(KEY_REPORT_LEN - 1));
        assert_eq!(d.len(ReportKind::Input, KEY_IN), Some(KEY_REPORT_LEN - 1));
        // Reports 2 and 6 exist on the device; they are blocked for every model.
        for id in [0x02u8, 0x06] {
            assert!(d.len(ReportKind::Output, id).is_some(), "{id:#04x}");
            assert!(
                crate::forbidden::check_hid_output(&[id, 0]).is_err(),
                "{id:#04x}"
            );
        }
        // The widest value still fits a report.
        let widest = BLOCK_WIDTHS.iter().flat_map(|b| b.iter()).max().unwrap();
        assert!(4 + widest <= BLOCK_REPORT_LEN);
    }

    #[test]
    fn questions_and_changes_are_zero_filled_to_the_full_length() {
        let q = Addr::block(1, 1).query().unwrap();
        assert_eq!(q, full("04 01 03 01"));
        assert_eq!(q.len(), 29);
        let q = Addr::Key(0x0d).query().unwrap();
        assert_eq!(q, full("08 0d 01"));
        assert_eq!(q.len(), 28);
        assert_eq!(Addr::Sub(2).query().unwrap(), full("08 0c 01 02"));
        let s = Addr::block(2, 2).set(&[1, 2, 3, 4, 5, 6, 7, 8, 9]).unwrap();
        assert_eq!(s, full("04 02 02 02 01 02 03 04 05 06 07 08 09"));
        assert_eq!(Addr::Sub(1).set(&[0x50]).unwrap(), full("08 0c 00 01 50"));
        assert_eq!(Addr::Key(0x01).set(&[0x02]).unwrap(), full("08 01 00 02"));
        // A value of the wrong width, or an address outside the map, makes no report.
        assert!(Addr::block(0, 1).set(&[0]).is_err());
        assert!(Addr::block(4, 0).query().is_err());
        assert!(Addr::block(0, 6).query().is_err());
        assert!(Addr::block(2, 4).query().is_err());
        assert!(Addr::Key(SUB_KEY).query().is_err());
        assert!(Addr::Sub(3).query().is_err());
    }

    #[test]
    fn answers_are_checked_byte_for_byte() {
        let a = Addr::block(1, 5);
        // The W2 answer about the gate's range.
        let r = full("03 01 41 80 86 6a 2d");
        assert_eq!(
            a.reply(&r).unwrap(),
            Reply::Value(&[0x80, 0x86, 0x6a, 0x2d])
        );
        // The answer to a write: zeros.
        assert_eq!(
            a.reply(&full("03 01 41")).unwrap(),
            Reply::Value(&[0, 0, 0, 0])
        );
        // Another block, another report: not this question's answer.
        assert_eq!(a.reply(&full("03 02 41 01")).unwrap(), Reply::NotMine);
        assert_eq!(a.reply(&full("07 01 41 01")).unwrap(), Reply::NotMine);
        // No 41, a stray byte after the value, the wrong length, nothing at all.
        assert!(a.reply(&full("03 01 40 80 86 6a 2d")).is_err());
        assert!(a.reply(&full("03 01 41 80 86 6a 2d 01")).is_err());
        assert!(a.reply(&hex("03 01 41 80 86 6a 2d")).is_err());
        assert!(a.reply(&[]).is_err());

        // Keys: the key must match.
        let k = Addr::Key(0x03);
        assert_eq!(k.reply(&full("07 03 41 01")).unwrap(), Reply::Value(&[1]));
        assert_eq!(k.reply(&full("07 04 41 5b")).unwrap(), Reply::NotMine);
        assert!(k.reply(&full("07 03 41 01 01")).is_err());

        // The sub-key: a read repeats the sub-index, a write does not.
        assert_eq!(
            Addr::Sub(1).reply(&full("07 0c 41 01 50")).unwrap(),
            Reply::Value(&[0x50])
        );
        assert_eq!(
            Addr::Sub(1).reply(&full("07 0c 41")).unwrap(),
            Reply::SubWritten
        );
        assert_eq!(
            Addr::Sub(1).reply(&full("07 0c 41 02 46")).unwrap(),
            Reply::NotMine
        );
        assert_eq!(
            Addr::Sub(0).reply(&full("07 0c 41 00 4b")).unwrap(),
            Reply::Value(&[0x4b])
        );
        assert_eq!(
            Addr::Sub(0).reply(&full("07 0c 41")).unwrap(),
            Reply::Value(&[0])
        );
        assert!(Addr::Sub(2).reply(&full("07 0c 41 02 46 01")).is_err());
    }

    #[test]
    fn shown_values_are_rounded_like_central() {
        assert_eq!(round_to(-0.001, 2), 0.0);
        assert!(round_to(-0.001, 2).is_sign_positive());
        assert_eq!(round_to(2135.6862, 2), 2135.69);
        assert_eq!(round_to(304.775, -1), 300.0);
        assert_eq!(hundredths(f64::from(-45.04f32)), -4504);
        assert_eq!(toggle("x", &[1]), Decoded::Value(Value::Bool(true)));
        assert!(matches!(toggle("x", &[2]), Decoded::Unknown(_)));
        assert_eq!(toggle_byte("x", Value::Bool(true)), Ok(1));
        assert!(toggle_byte("x", Value::Number(1.0)).is_err());
    }
}
