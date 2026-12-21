//! A small reader for HID report descriptors (the generic item format of the HID 1.11
//! specification, section 6.2.2), written from the specification.
//!
//! It answers two questions about a device's own descriptor, read from sysfs (no I/O to the device):
//! does the interface use a vendor-defined usage page (that is how the control interface is found,
//! never by interface number), and which report ids and sizes does it declare for each direction
//! (so the transport can refuse a report the device itself does not describe).

use std::collections::BTreeMap;

/// The three kinds of report a HID interface has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReportKind {
    /// Device to host.
    Input,
    /// Host to device.
    Output,
    /// Both ways, over the control endpoint.
    Feature,
}

/// What a report descriptor declares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReportDescriptor {
    /// Every usage page the descriptor names, in order, without repeats.
    pub usage_pages: Vec<u16>,
    /// Report length in bytes (without the report id byte) per kind and report id. Report id `0`
    /// means the device does not number its reports.
    pub reports: BTreeMap<(ReportKind, u8), usize>,
}

/// The first vendor-defined usage page (`0xFF00..=0xFFFF`).
pub const VENDOR_PAGE_START: u16 = 0xFF00;

impl ReportDescriptor {
    /// True when the descriptor names a vendor-defined usage page.
    pub fn has_vendor_page(&self) -> bool {
        self.usage_pages.iter().any(|p| *p >= VENDOR_PAGE_START)
    }

    /// True when the device numbers its reports (the first byte of each report is its id).
    pub fn numbered(&self) -> bool {
        self.reports.keys().any(|(_, id)| *id != 0)
    }

    /// The length in bytes of report `id` of `kind` (without the id byte), if declared.
    pub fn len(&self, kind: ReportKind, id: u8) -> Option<usize> {
        self.reports.get(&(kind, id)).copied()
    }

    /// Reads a descriptor. Returns `None` when it is cut short or malformed.
    pub fn parse(data: &[u8]) -> Option<ReportDescriptor> {
        #[derive(Clone, Copy, Default)]
        struct Globals {
            page: u16,
            size: u32,
            count: u32,
            id: u8,
        }
        let mut out = ReportDescriptor::default();
        let mut bits: BTreeMap<(ReportKind, u8), u64> = BTreeMap::new();
        let mut g = Globals::default();
        let mut stack: Vec<Globals> = Vec::new();
        let mut i = 0;
        while i < data.len() {
            let prefix = data[i];
            if prefix == 0xFE {
                // A long item: size, tag, data. None are defined; skip it.
                let size = usize::from(*data.get(i + 1)?);
                i = i.checked_add(3 + size)?;
                if i > data.len() {
                    return None;
                }
                continue;
            }
            let size = match prefix & 0x03 {
                3 => 4,
                n => usize::from(n),
            };
            let body = data.get(i + 1..i + 1 + size)?;
            let value = body
                .iter()
                .rev()
                .fold(0u32, |acc, b| (acc << 8) | u32::from(*b));
            let kind = (prefix >> 2) & 0x03;
            let tag = prefix >> 4;
            match (kind, tag) {
                // Main items.
                (0, 0x8 | 0x9 | 0xB) => {
                    let which = match tag {
                        0x8 => ReportKind::Input,
                        0x9 => ReportKind::Output,
                        _ => ReportKind::Feature,
                    };
                    // Saturating: a hostile descriptor must not overflow (and panic) here.
                    let total = bits.entry((which, g.id)).or_insert(0);
                    *total = total.saturating_add(u64::from(g.size) * u64::from(g.count));
                }
                // Global items.
                (1, 0x0) => {
                    // Usage page values are 16 bits.
                    g.page = value as u16;
                    if !out.usage_pages.contains(&g.page) {
                        out.usage_pages.push(g.page);
                    }
                }
                (1, 0x7) => g.size = value,
                (1, 0x8) => g.id = u8::try_from(value).ok()?,
                (1, 0x9) => g.count = value,
                (1, 0xA) => stack.push(g),
                (1, 0xB) => g = stack.pop()?,
                // Local usage with a 32-bit value carries its own page in the high half.
                (2, 0x0) if size == 4 => {
                    let page = (value >> 16) as u16;
                    if !out.usage_pages.contains(&page) {
                        out.usage_pages.push(page);
                    }
                }
                _ => {}
            }
            i += 1 + size;
        }
        out.reports = bits
            .into_iter()
            .map(|(k, b)| (k, usize::try_from(b.div_ceil(8)).unwrap_or(usize::MAX)))
            .collect();
        Some(out)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A made-up vendor-page descriptor (not any real device's): report 0x10 out, 6 bytes; report
    /// 0x11 in, 6 bytes.
    pub(crate) const VENDOR: &[u8] = &[
        0x06, 0x00, 0xFF, // Usage Page (vendor 0xFF00)
        0x09, 0x01, // Usage (1)
        0xA1, 0x01, // Collection (Application)
        0x75, 0x08, // Report Size (8)
        0x95, 0x06, // Report Count (6)
        0x85, 0x10, // Report ID (0x10)
        0x09, 0x02, // Usage (2)
        0x91, 0x02, // Output (Data, Var, Abs)
        0x85, 0x11, // Report ID (0x11)
        0x09, 0x03, // Usage (3)
        0x81, 0x02, // Input (Data, Var, Abs)
        0xC0, // End Collection
    ];

    /// A keyboard-like descriptor on the generic desktop page, without report ids.
    pub(crate) const KEYBOARD: &[u8] = &[
        0x05, 0x01, // Usage Page (Generic Desktop)
        0x09, 0x06, // Usage (Keyboard)
        0xA1, 0x01, // Collection (Application)
        0x75, 0x08, // Report Size (8)
        0x95, 0x08, // Report Count (8)
        0x81, 0x00, // Input
        0xC0,
    ];

    #[test]
    fn reads_pages_ids_and_lengths() {
        let d = ReportDescriptor::parse(VENDOR).unwrap();
        assert!(d.has_vendor_page());
        assert!(d.numbered());
        assert_eq!(d.len(ReportKind::Output, 0x10), Some(6));
        assert_eq!(d.len(ReportKind::Input, 0x11), Some(6));
        assert_eq!(d.len(ReportKind::Output, 0x11), None);

        let k = ReportDescriptor::parse(KEYBOARD).unwrap();
        assert!(!k.has_vendor_page());
        assert!(!k.numbered());
        assert_eq!(k.len(ReportKind::Input, 0), Some(8));
    }

    #[test]
    fn huge_sizes_do_not_overflow() {
        // Report Size and Report Count at u32::MAX, three Output items: saturates, no panic.
        let mut d = vec![0x77, 0xFF, 0xFF, 0xFF, 0xFF, 0x97, 0xFF, 0xFF, 0xFF, 0xFF];
        d.extend([0x91, 0x02, 0x91, 0x02, 0x91, 0x02]);
        let r = ReportDescriptor::parse(&d).unwrap();
        assert!(r.len(ReportKind::Output, 0).unwrap() > 1 << 60);
    }

    #[test]
    fn a_cut_descriptor_is_refused() {
        assert_eq!(ReportDescriptor::parse(&[0x06, 0x00]), None);
        assert_eq!(ReportDescriptor::parse(&[0xB4]), None); // Pop without Push
        assert_eq!(
            ReportDescriptor::parse(&[]),
            Some(ReportDescriptor::default())
        );
    }
}
