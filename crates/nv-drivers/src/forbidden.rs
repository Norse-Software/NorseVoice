//! Commands that must never reach a device (CONTRIBUTING.md).
//!
//! Every outgoing HID report passes [`check_hid_output`]: it is the only constructor of
//! [`CheckedReport`](crate::transport::CheckedReport), and transports send nothing else. The list
//! is a hypothesis from public descriptions (our design notes, section 6)
//! and grows as our own captures show more; it never shrinks without a decision in
//! the decision log.

use std::fmt;

/// A report that was stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocked {
    /// The report id.
    pub report_id: u8,
    /// Why.
    pub reason: &'static str,
}

impl fmt::Display for Blocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "report {:#04x} is never sent: {}",
            self.report_id, self.reason
        )
    }
}

impl std::error::Error for Blocked {}

/// Report ids that are blocked whatever their content.
///
/// Both are output reports of the RØDE DSP microphones (PodMic USB, NT-USB+) that RØDE Central
/// never sent in our own captures (our PodMic USB protocol notes, chapter 6). No other device we
/// know declares either as an output report (the Wireless Micro's report 6 is an input report).
const BLOCKED_REPORTS: &[(u8, &str)] = &[
    (
        0x02,
        "the service report (reboot to bootloader, halt, factory test, raw writes to the audio chip)",
    ),
    (
        0x06,
        "an output report RØDE Central never sends to the PodMic USB or the NT-USB+; what it does \
         is not known, so it is never sent",
    ),
];

/// Checks one outgoing HID report (the first byte is the report id).
pub fn check_hid_output(report: &[u8]) -> Result<(), Blocked> {
    let Some(&id) = report.first() else {
        return Err(Blocked {
            report_id: 0,
            reason: "an empty report",
        });
    };
    match BLOCKED_REPORTS.iter().find(|(r, _)| *r == id) {
        Some((_, reason)) => Err(Blocked {
            report_id: id,
            reason,
        }),
        None => Ok(()),
    }
}

/// The order of a value's bytes on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteOrder {
    /// Least significant byte first.
    Little,
    /// Most significant byte first.
    Big,
}

/// How a value's bytes are read as a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Number {
    /// An unsigned integer.
    Unsigned,
    /// A two's complement integer.
    Signed,
    /// An IEEE 754 single (the field must be 4 bytes).
    F32,
}

/// Where a value sits in a report and how it is read: `width` bytes (1 to 8) **right after the
/// prefix**, in `order`, read as `number`. Every byte after the value must be zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValueField {
    /// Bytes, 1 to 8.
    pub width: usize,
    /// Byte order.
    pub order: ByteOrder,
    /// How the bytes are read as a number.
    pub number: Number,
}

impl ValueField {
    /// One unsigned byte.
    pub const U8: ValueField = ValueField {
        width: 1,
        order: ByteOrder::Little,
        number: Number::Unsigned,
    };

    fn problem(&self) -> Option<String> {
        if !(1..=8).contains(&self.width) {
            return Some(format!("a value of {} bytes (1 to 8 allowed)", self.width));
        }
        if self.number == Number::F32 && self.width != 4 {
            return Some("a 32-bit float that is not 4 bytes".into());
        }
        None
    }

    /// The raw bits of the value at the start of `bytes` (`width` bytes, in `order`).
    fn raw(&self, bytes: &[u8]) -> u64 {
        let b = &bytes[..self.width];
        let mut raw = 0u64;
        match self.order {
            ByteOrder::Big => b.iter().for_each(|x| raw = raw << 8 | u64::from(*x)),
            ByteOrder::Little => b.iter().rev().for_each(|x| raw = raw << 8 | u64::from(*x)),
        }
        raw
    }

    /// True when `raw` fits in `width` bytes.
    fn fits(&self, raw: u64) -> bool {
        self.width >= 8 || raw >> (8 * self.width) == 0
    }

    /// The number `raw` stands for, or `None` for a float that is not finite.
    fn number(&self, raw: u64) -> Option<f64> {
        match self.number {
            Number::Unsigned => Some(raw as f64),
            Number::Signed => {
                let shift = 64 - 8 * self.width as u32;
                Some(((raw << shift) as i64 >> shift) as f64)
            }
            Number::F32 => {
                let f = f32::from_bits(u32::try_from(raw).ok()?);
                f.is_finite().then_some(f64::from(f))
            }
        }
    }
}

/// Whether a formula for a stepless value has been checked against our own captures (the harvest
/// plan, our capture plan section 7.3). Only [`FitsEveryOwnPoint`](Self::FitsEveryOwnPoint)
/// lets a [`Stepless`] range through; it is set by hand, and only when the formula gives exactly
/// the value Central showed for **every** point in our own captures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormulaFit {
    /// Not checked (or it missed a point): the range lets nothing through.
    NotChecked,
    /// The formula hits every point of our own.
    FitsEveryOwnPoint {
        /// The formula, for people (`"dB = raw / 256 - 96"`).
        formula: &'static str,
        /// The capture sessions that hold the points (`"W12, W16"`).
        captures: &'static str,
    },
}

/// The fewest distinct points of our own a stepless range needs (the plan takes five fixed points
/// per slider; two always fit a line).
pub const STEPLESS_MIN_POINTS: usize = 3;

/// The widest stepless integer, in bytes: 48 bits, so every value is exact as an `f64`. Wider
/// integers can still be allowed value by value ([`AllowedValue::Seen`]).
pub const STEPLESS_MAX_INT_WIDTH: usize = 6;

/// A stepless value: anything on the grid `min + n * step` from `min` to `max`, where `min` and
/// `max` are the smallest and largest values seen in our own captures, and every point we saw is
/// on the grid. Lets nothing through unless [`formula`](Self::formula) is
/// [`FormulaFit::FitsEveryOwnPoint`] and [`problem`](Self::problem) finds nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stepless {
    /// Where the value sits and how it is read.
    pub field: ValueField,
    /// The smallest value seen, as a number ([`Number`] of the field).
    pub min: f64,
    /// The largest value seen.
    pub max: f64,
    /// The grid, from `min`.
    pub step: f64,
    /// The raw bits of every point in our own captures.
    pub seen: &'static [u64],
    /// The explicit flag: does a formula hit every one of our points?
    pub formula: FormulaFit,
}

impl Stepless {
    /// Why this range must not let anything through, or `None` when it may.
    pub fn problem(&self) -> Option<String> {
        if let Some(p) = self.field.problem() {
            return Some(p);
        }
        if self.formula == FormulaFit::NotChecked {
            return Some("no formula has been checked against every point of our own".into());
        }
        let integer = self.field.number != Number::F32;
        let bounds = [self.min, self.max, self.step];
        if bounds.iter().any(|x| !x.is_finite()) || self.step <= 0.0 || self.min > self.max {
            return Some("the range is not a range".into());
        }
        if integer && bounds.iter().any(|x| x.fract() != 0.0) {
            return Some("an integer range with fractions".into());
        }
        if integer && self.field.width > STEPLESS_MAX_INT_WIDTH {
            return Some(format!(
                "a stepless integer of {} bytes (at most {STEPLESS_MAX_INT_WIDTH}, so every value \
                 is exact)",
                self.field.width
            ));
        }
        let mut points = Vec::new();
        for &raw in self.seen {
            let Some(n) = self
                .field
                .fits(raw)
                .then(|| self.field.number(raw))
                .flatten()
            else {
                return Some(format!("seen value {raw:#x} does not fit the field"));
            };
            if !self.on_grid(n) {
                return Some(format!("seen value {n} is not on the grid"));
            }
            points.push(n);
        }
        points.sort_by(f64::total_cmp);
        points.dedup();
        if points.len() < STEPLESS_MIN_POINTS {
            return Some(format!(
                "{} points of our own, at least {STEPLESS_MIN_POINTS} needed",
                points.len()
            ));
        }
        if points.first() != Some(&self.min) || points.last() != Some(&self.max) {
            return Some("min and max must be the smallest and largest values we have seen".into());
        }
        None
    }

    /// True when `n` is in `min..=max` and on the grid.
    fn on_grid(&self, n: f64) -> bool {
        if !(self.min..=self.max).contains(&n) {
            return false;
        }
        if self.field.number == Number::F32 {
            let k = (n - self.min) / self.step;
            // Single precision: a point within a millionth of a step of the grid is on it.
            (k - k.round()).abs() <= 1e-6 * k.abs().max(1.0)
        } else {
            // At most STEPLESS_MAX_INT_WIDTH bytes: every value is a whole number exact in f64.
            let d = n as i64 - self.min as i64;
            d % (self.step as i64) == 0
        }
    }
}

/// The value an allowed report carries, if any.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AllowedValue {
    /// No value: the prefix, then zeros only.
    None,
    /// One byte right after the prefix, out of the list (the Wireless Micro's commands).
    Byte(&'static [u8]),
    /// A value of `field.width` bytes right after the prefix whose raw bits are exactly one of
    /// `seen`: values written by Central in our own captures, for settings with fixed steps.
    Seen {
        /// Where the value sits and how it is read.
        field: ValueField,
        /// Raw bits, each seen in our own captures.
        seen: &'static [u64],
    },
    /// A stepless value between the smallest and largest seen; see [`Stepless`].
    Stepless(Stepless),
}

impl AllowedValue {
    fn width(&self) -> usize {
        match self {
            AllowedValue::None => 0,
            AllowedValue::Byte(_) => 1,
            AllowedValue::Seen { field, .. } => field.width,
            AllowedValue::Stepless(s) => s.field.width,
        }
    }

    /// Why this value description must not let anything through, or `None`.
    pub fn problem(&self) -> Option<String> {
        match self {
            AllowedValue::None => None,
            AllowedValue::Byte([]) => Some("an empty list of bytes".into()),
            AllowedValue::Byte(_) => None,
            AllowedValue::Seen { field, seen } => {
                if let Some(p) = field.problem() {
                    Some(p)
                } else if seen.is_empty() {
                    Some("an empty list of seen values".into())
                } else {
                    seen.iter()
                        .find(|r| !field.fits(**r))
                        .map(|r| format!("seen value {r:#x} does not fit {} bytes", field.width))
                }
            }
            AllowedValue::Stepless(s) => s.problem(),
        }
    }

    /// True when `bytes` (starting right after the prefix) hold an allowed value.
    fn allows(&self, bytes: &[u8]) -> bool {
        if self.problem().is_some() || bytes.len() < self.width() {
            return false;
        }
        match self {
            AllowedValue::None => true,
            AllowedValue::Byte(v) => v.contains(&bytes[0]),
            AllowedValue::Seen { field, seen } => seen.contains(&field.raw(bytes)),
            AllowedValue::Stepless(s) => s
                .field
                .number(s.field.raw(bytes))
                .is_some_and(|n| s.on_grid(n)),
        }
    }
}

/// One report shape a model's codec may send: exactly `len` bytes (report id included), starting
/// with `prefix`, then the value (if any) right after the prefix, then zeros only.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AllowedReport {
    /// The first bytes, report id first.
    pub prefix: &'static [u8],
    /// The value after the prefix.
    pub value: AllowedValue,
    /// The whole length, report id included.
    pub len: usize,
}

impl AllowedReport {
    /// Why this entry must not let anything through, or `None` when it is well formed. A malformed
    /// entry matches nothing; [`check_list`] finds them in tests.
    pub fn problem(&self) -> Option<String> {
        if self.prefix.is_empty() {
            return Some("an empty prefix".into());
        }
        if self.prefix.len() + self.value.width() > self.len {
            return Some("the prefix and the value do not fit in the report".into());
        }
        self.value.problem()
    }

    fn matches(&self, report: &[u8]) -> bool {
        // The cheap tests first; a malformed entry still matches nothing.
        if report.len() != self.len || !report.starts_with(self.prefix) || self.problem().is_some()
        {
            return false;
        }
        let rest = &report[self.prefix.len()..];
        if !self.value.allows(rest) {
            return false;
        }
        rest[self.value.width()..].iter().all(|b| *b == 0)
    }
}

/// Checks a model's allow list: every entry well formed, and none whose report id is on the block
/// list. For each codec's tests.
pub fn check_list(allowed: &[AllowedReport]) -> Result<(), String> {
    for (i, a) in allowed.iter().enumerate() {
        if let Some(p) = a.problem() {
            return Err(format!("entry {i} ({:02x?}): {p}", a.prefix));
        }
        if let Err(b) = check_hid_output(a.prefix) {
            return Err(format!("entry {i}: {b}"));
        }
    }
    Ok(())
}

/// Checks one outgoing report against a model's allow list, after [`check_hid_output`]. Anything
/// the list does not describe exactly is refused: a model sends only report shapes that our own
/// captures have shown (CONTRIBUTING.md). An empty list allows nothing.
pub fn check_allowed(allowed: &[AllowedReport], report: &[u8]) -> Result<(), Blocked> {
    if allowed.iter().any(|a| a.matches(report)) {
        return Ok(());
    }
    Err(Blocked {
        report_id: report.first().copied().unwrap_or(0),
        reason: "this model's driver sends only report shapes seen in our own captures, and this \
                 is not one of them",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::CheckedReport;

    #[test]
    fn only_exact_shapes_on_the_allow_list_pass() {
        const LIST: &[AllowedReport] = &[
            AllowedReport {
                prefix: &[0x09, 0x3e, 0x01],
                value: AllowedValue::None,
                len: 6,
            },
            AllowedReport {
                prefix: &[0x09, 0x3e, 0x00],
                value: AllowedValue::Byte(&[0x0a, 0x10]),
                len: 6,
            },
        ];
        assert!(check_allowed(LIST, &[0x09, 0x3e, 0x01, 0, 0, 0]).is_ok());
        assert!(check_allowed(LIST, &[0x09, 0x3e, 0x00, 0x10, 0, 0]).is_ok());
        // A value not on the list, a stray byte, a wrong length, another command, nothing at all.
        assert!(check_allowed(LIST, &[0x09, 0x3e, 0x00, 0x11, 0, 0]).is_err());
        assert!(check_allowed(LIST, &[0x09, 0x3e, 0x00, 0x10, 0, 1]).is_err());
        assert!(check_allowed(LIST, &[0x09, 0x3e, 0x01, 0, 0]).is_err());
        assert!(check_allowed(LIST, &[0x09, 0x3f, 0x01, 0, 0, 0]).is_err());
        assert!(check_allowed(LIST, &[]).is_err());
        assert!(check_allowed(&[], &[0x09, 0x3e, 0x01, 0, 0, 0]).is_err());
    }

    #[test]
    fn the_service_report_never_passes() {
        assert!(check_hid_output(&[0x02, 0x00]).is_err());
        assert!(check_hid_output(&[]).is_err());
        // Whatever its length and content: multi-byte values change nothing here.
        for len in 1..=64usize {
            for fill in [0x00, 0x01, 0x7f, 0xff] {
                let mut r = vec![fill; len];
                r[0] = 0x02;
                assert!(check_hid_output(&r).is_err(), "{len} {fill:#x}");
            }
        }
        assert!(BLOCKED_REPORTS.iter().any(|(id, _)| *id == 0x02));
    }

    #[test]
    fn the_dsp_microphones_unused_output_report_never_passes() {
        for len in 1..=64usize {
            for fill in [0x00, 0x01, 0x41, 0xff] {
                let mut r = vec![fill; len];
                r[0] = 0x06;
                let err = check_hid_output(&r).unwrap_err();
                assert_eq!(err.report_id, 0x06, "{len} {fill:#x}");
            }
        }
        // Report ids next to it are not blocked here (the models' allow lists decide).
        assert!(check_hid_output(&[0x05, 0x00]).is_ok());
        assert!(check_hid_output(&[0x07, 0x00]).is_ok());
    }

    /// A made-up value field: 2 bytes, little endian, unsigned (no device's real encoding).
    const LE16: ValueField = ValueField {
        width: 2,
        order: ByteOrder::Little,
        number: Number::Unsigned,
    };

    const FIT: FormulaFit = FormulaFit::FitsEveryOwnPoint {
        formula: "made up for a test",
        captures: "none",
    };

    fn report(prefix: &[u8], value: &[u8], len: usize) -> Vec<u8> {
        let mut r = prefix.to_vec();
        r.extend_from_slice(value);
        r.resize(len, 0);
        r
    }

    #[test]
    fn multi_byte_values_pass_only_when_seen() {
        const LIST: &[AllowedReport] = &[
            AllowedReport {
                prefix: &[0x11, 0x20],
                value: AllowedValue::Seen {
                    field: LE16,
                    seen: &[0x0000, 0x0120, 0x1000],
                },
                len: 8,
            },
            AllowedReport {
                prefix: &[0x11, 0x21],
                value: AllowedValue::Seen {
                    field: ValueField {
                        width: 4,
                        order: ByteOrder::Big,
                        number: Number::Unsigned,
                    },
                    seen: &[0x0102_0304],
                },
                len: 8,
            },
        ];
        check_list(LIST).unwrap();
        assert!(check_allowed(LIST, &report(&[0x11, 0x20], &[0x20, 0x01], 8)).is_ok());
        assert!(check_allowed(LIST, &report(&[0x11, 0x20], &[0x00, 0x10], 8)).is_ok());
        assert!(check_allowed(LIST, &report(&[0x11, 0x20], &[0, 0], 8)).is_ok());
        assert!(check_allowed(LIST, &report(&[0x11, 0x21], &[1, 2, 3, 4], 8)).is_ok());
        // The neighbour of a seen value, the wrong byte order, a stray byte after the value, a
        // short report.
        assert!(check_allowed(LIST, &report(&[0x11, 0x20], &[0x21, 0x01], 8)).is_err());
        assert!(check_allowed(LIST, &report(&[0x11, 0x20], &[0x01, 0x20], 8)).is_err());
        assert!(check_allowed(LIST, &report(&[0x11, 0x21], &[4, 3, 2, 1], 8)).is_err());
        assert!(check_allowed(LIST, &report(&[0x11, 0x20], &[0x20, 0x01, 0x01], 8)).is_err());
        assert!(check_allowed(LIST, &report(&[0x11, 0x20], &[0x20, 0x01], 7)).is_err());
        assert!(check_allowed(LIST, &[0x11, 0x20, 0x20]).is_err());
    }

    fn stepless(formula: FormulaFit, seen: &'static [u64]) -> [AllowedReport; 1] {
        [AllowedReport {
            prefix: &[0x12, 0x30],
            value: AllowedValue::Stepless(Stepless {
                field: LE16,
                min: 100.0,
                max: 400.0,
                step: 5.0,
                seen,
                formula,
            }),
            len: 6,
        }]
    }

    #[test]
    fn a_stepless_range_needs_the_flag_and_lets_only_its_grid_through() {
        let list = stepless(FIT, &[100, 175, 250, 325, 400]);
        check_list(&list).unwrap();
        let r = |v: u16| report(&[0x12, 0x30], &v.to_le_bytes(), 6);
        for v in [100, 105, 250, 395, 400] {
            assert!(check_allowed(&list, &r(v)).is_ok(), "{v}");
        }
        for v in [0, 95, 99, 101, 252, 401, 405, 0xffff] {
            assert!(check_allowed(&list, &r(v)).is_err(), "{v}");
        }

        // The same range without the flag lets nothing through, not even a point we saw.
        let off = stepless(FormulaFit::NotChecked, &[100, 175, 250, 325, 400]);
        assert!(check_list(&off).is_err());
        for v in [100, 250, 400] {
            assert!(check_allowed(&off, &r(v)).is_err(), "{v}");
        }
        // Too few points of our own, ends we never saw, or a point off the grid: nothing either.
        for seen in [
            &[100, 400][..],
            &[100, 250, 300][..],
            &[150, 250, 400][..],
            &[100, 252, 400][..],
        ] {
            let seen: &'static [u64] = Box::leak(seen.to_vec().into_boxed_slice());
            let bad = stepless(FIT, seen);
            assert!(check_list(&bad).is_err(), "{seen:?}");
            assert!(check_allowed(&bad, &r(250)).is_err(), "{seen:?}");
        }
    }

    #[test]
    fn signed_and_float_values_are_read_as_described() {
        // -48.0 to 0.0 dB in steps of 0.5, as signed 1/256 dB, big endian (made up).
        let signed = [AllowedReport {
            prefix: &[0x13],
            value: AllowedValue::Stepless(Stepless {
                field: ValueField {
                    width: 2,
                    order: ByteOrder::Big,
                    number: Number::Signed,
                },
                min: -12288.0,
                max: 0.0,
                step: 128.0,
                seen: &[0xd000, 0xe000, 0xf000, 0x0000],
                formula: FIT,
            }),
            len: 4,
        }];
        check_list(&signed).unwrap();
        let s = |v: i16| report(&[0x13], &v.to_be_bytes(), 4);
        assert!(check_allowed(&signed, &s(-12288)).is_ok());
        assert!(check_allowed(&signed, &s(-128)).is_ok());
        assert!(check_allowed(&signed, &s(0)).is_ok());
        assert!(check_allowed(&signed, &s(128)).is_err());
        assert!(check_allowed(&signed, &s(-12416)).is_err());
        assert!(check_allowed(&signed, &s(-100)).is_err());

        // 0.1 to 10.0 ms in steps of 0.1, as a little-endian f32 (made up).
        const FLOAT_SEEN: &[u64] = &[
            0.1f32.to_bits() as u64,
            2.5f32.to_bits() as u64,
            10.0f32.to_bits() as u64,
        ];
        let float = [AllowedReport {
            prefix: &[0x14],
            value: AllowedValue::Stepless(Stepless {
                field: ValueField {
                    width: 4,
                    order: ByteOrder::Little,
                    number: Number::F32,
                },
                min: f64::from(0.1f32),
                max: f64::from(10.0f32),
                step: f64::from(0.1f32),
                seen: FLOAT_SEEN,
                formula: FIT,
            }),
            len: 6,
        }];
        check_list(&float).unwrap();
        let f = |v: f32| report(&[0x14], &v.to_le_bytes(), 6);
        assert!(check_allowed(&float, &f(0.1)).is_ok());
        assert!(check_allowed(&float, &f(5.0)).is_ok());
        assert!(check_allowed(&float, &f(10.0)).is_ok());
        assert!(check_allowed(&float, &f(0.15)).is_err());
        assert!(check_allowed(&float, &f(10.1)).is_err());
        assert!(check_allowed(&float, &f(f32::NAN)).is_err());
        assert!(check_allowed(&float, &f(f32::INFINITY)).is_err());
    }

    #[test]
    fn malformed_entries_match_nothing() {
        let bad = [
            // A value of 9 bytes, a float of 2 bytes, nothing seen, a value past the end.
            AllowedValue::Seen {
                field: ValueField { width: 9, ..LE16 },
                seen: &[1],
            },
            AllowedValue::Seen {
                field: ValueField {
                    number: Number::F32,
                    ..LE16
                },
                seen: &[1],
            },
            AllowedValue::Seen {
                field: LE16,
                seen: &[],
            },
            AllowedValue::Seen {
                field: LE16,
                seen: &[0x1_0000],
            },
            AllowedValue::Byte(&[]),
            // A stepless integer too wide to be exact.
            AllowedValue::Stepless(Stepless {
                field: ValueField { width: 8, ..LE16 },
                min: 0.0,
                max: 2.0,
                step: 1.0,
                seen: &[0, 1, 2],
                formula: FIT,
            }),
        ];
        for value in bad {
            let list = [AllowedReport {
                prefix: &[0x15],
                value,
                len: 12,
            }];
            assert!(check_list(&list).is_err(), "{value:?}");
            for v in 0..=2u8 {
                assert!(check_allowed(&list, &report(&[0x15], &[v], 12)).is_err());
            }
        }
        let past_end = [AllowedReport {
            prefix: &[0x15, 0x01],
            value: AllowedValue::Seen {
                field: LE16,
                seen: &[0],
            },
            len: 3,
        }];
        assert!(check_list(&past_end).is_err());
        assert!(check_allowed(&past_end, &[0x15, 0x01, 0x00]).is_err());
    }

    #[test]
    fn a_list_may_not_name_a_blocked_report() {
        let list = [AllowedReport {
            prefix: &[0x02],
            value: AllowedValue::Seen {
                field: LE16,
                seen: &[0x0102],
            },
            len: 4,
        }];
        let err = check_list(&list).unwrap_err();
        assert!(err.contains("never sent"), "{err}");
        // check_allowed alone does not look at the block list; the driver runs both, the block
        // list first (see hid.rs), so such an entry still never reaches a device.
        assert!(CheckedReport::new(report(&[0x02], &[0x02, 0x01], 4)).is_err());
    }
}
