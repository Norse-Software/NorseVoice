//! Normalised transfer model shared by all capture formats.

use serde::Serialize;

/// Transfer direction as seen from the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Dir {
    /// Host to device.
    Out,
    /// Device to host.
    In,
}

impl Dir {
    pub fn arrow(self) -> &'static str {
        match self {
            Dir::Out => "H>D",
            Dir::In => "D>H",
        }
    }
}

/// USB transfer type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Kind {
    Control,
    Interrupt,
    Bulk,
    Iso,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Control => "control",
            Kind::Interrupt => "interrupt",
            Kind::Bulk => "bulk",
            Kind::Iso => "iso",
        }
    }
}

/// The eight bytes of a control transfer setup packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Setup {
    pub bm_request_type: u8,
    pub b_request: u8,
    pub w_value: u16,
    pub w_index: u16,
    pub w_length: u16,
}

/// Request type bits 6..5 of `bmRequestType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReqType {
    Standard,
    Class,
    Vendor,
    Reserved,
}

impl Setup {
    /// Parses the eight setup bytes (little endian, as on the wire).
    pub fn parse(b: &[u8]) -> Option<Setup> {
        if b.len() < 8 {
            return None;
        }
        Some(Setup {
            bm_request_type: b[0],
            b_request: b[1],
            w_value: u16::from_le_bytes([b[2], b[3]]),
            w_index: u16::from_le_bytes([b[4], b[5]]),
            w_length: u16::from_le_bytes([b[6], b[7]]),
        })
    }

    pub fn req_type(&self) -> ReqType {
        match (self.bm_request_type >> 5) & 3 {
            0 => ReqType::Standard,
            1 => ReqType::Class,
            2 => ReqType::Vendor,
            _ => ReqType::Reserved,
        }
    }

    /// 0 device, 1 interface, 2 endpoint, 3 other.
    pub fn recipient(&self) -> u8 {
        self.bm_request_type & 0x1f
    }

    pub fn is_in(&self) -> bool {
        self.bm_request_type & 0x80 != 0
    }

    /// Descriptor type for GET_DESCRIPTOR/SET_DESCRIPTOR (high byte of wValue).
    pub fn descriptor_type(&self) -> u8 {
        (self.w_value >> 8) as u8
    }

    /// The interface number a class request addresses (low byte of wIndex).
    pub fn interface(&self) -> u8 {
        (self.w_index & 0xff) as u8
    }

    /// Request name. `class` is the interface class of the addressed interface when known
    /// (1 = audio, 3 = HID); it is needed because class request 1 means SET_CUR for audio
    /// but GET_REPORT for HID.
    pub fn name(&self, class: Option<u8>) -> String {
        let r = self.b_request;
        match self.req_type() {
            ReqType::Standard => match r {
                0 => "GET_STATUS",
                1 => "CLEAR_FEATURE",
                3 => "SET_FEATURE",
                5 => "SET_ADDRESS",
                6 => "GET_DESCRIPTOR",
                7 => "SET_DESCRIPTOR",
                8 => "GET_CONFIGURATION",
                9 => "SET_CONFIGURATION",
                10 => "GET_INTERFACE",
                11 => "SET_INTERFACE",
                12 => "SYNCH_FRAME",
                _ => return format!("STD_0x{r:02x}"),
            }
            .to_string(),
            ReqType::Class => {
                let hid = match r {
                    1 => Some("GET_REPORT"),
                    2 => Some("GET_IDLE"),
                    3 => Some("GET_PROTOCOL"),
                    9 => Some("SET_REPORT"),
                    0x0a => Some("SET_IDLE"),
                    0x0b => Some("SET_PROTOCOL"),
                    _ => None,
                };
                let uac = match r {
                    0x01 => Some("SET_CUR"),
                    0x81 => Some("GET_CUR"),
                    0x02 => Some("SET_MIN"),
                    0x82 => Some("GET_MIN"),
                    0x03 => Some("SET_MAX"),
                    0x83 => Some("GET_MAX"),
                    0x04 => Some("SET_RES"),
                    0x84 => Some("GET_RES"),
                    0x05 => Some("SET_MEM"),
                    0x85 => Some("GET_MEM"),
                    0xff => Some("GET_STAT"),
                    _ => None,
                };
                match (class, hid, uac) {
                    (Some(3), Some(n), _) => n.to_string(),
                    (Some(1), _, Some(n)) => n.to_string(),
                    (_, Some(a), Some(b)) => format!("{b}|{a}"),
                    (_, Some(n), None) | (_, None, Some(n)) => n.to_string(),
                    _ => format!("CLASS_0x{r:02x}"),
                }
            }
            ReqType::Vendor => format!("VENDOR_0x{r:02x}"),
            ReqType::Reserved => format!("RESERVED_0x{r:02x}"),
        }
    }
}

/// One normalised USB transfer.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Transfer {
    /// Sequence number within the file after normalisation.
    pub idx: usize,
    /// Seconds since the first packet in the file.
    pub t: f64,
    pub bus: u16,
    pub device: u16,
    /// Endpoint address including the direction bit (0x81 = EP1 IN).
    pub ep: u8,
    pub dir: Dir,
    pub kind: Kind,
    pub setup: Option<Setup>,
    /// Interface class of the addressed interface (control requests only), filled by `learn`.
    pub class: Option<u8>,
    pub data: Vec<u8>,
    /// Packet count for isochronous transfers (data is not kept).
    pub iso_packets: u32,
}

impl Transfer {
    pub fn hex(&self) -> String {
        hex(&self.data)
    }

    /// Request name for control transfers.
    pub fn req_name(&self) -> Option<String> {
        self.setup.map(|s| s.name(self.class))
    }

    /// True for class requests that are HID by class or by unambiguous request number,
    /// for standard HID report descriptor reads, and for interrupt transfers.
    pub fn is_hid(&self) -> bool {
        if self.kind == Kind::Interrupt {
            return true;
        }
        let Some(s) = self.setup else { return false };
        match s.req_type() {
            ReqType::Class => match self.class {
                Some(c) => c == 3,
                None => matches!(s.b_request, 2 | 3 | 9 | 0x0a | 0x0b),
            },
            ReqType::Standard => s.is_in() && s.descriptor_type() == 0x22 && s.b_request == 6,
            _ => false,
        }
    }

    /// True for class-specific control requests (UAC, HID, ...).
    pub fn is_class(&self) -> bool {
        self.setup.is_some_and(|s| s.req_type() == ReqType::Class)
    }

    /// True for GET_DESCRIPTOR of a string descriptor.
    pub fn is_string_descriptor(&self) -> bool {
        self.setup.is_some_and(|s| {
            s.req_type() == ReqType::Standard && s.b_request == 6 && s.descriptor_type() == 3
        })
    }

    /// One-line description for `list`.
    pub fn line(&self) -> String {
        let mut s = format!(
            "{:>9.4} #{:<5} {}.{} ep{:#04x} {:<9} {}",
            self.t,
            self.idx,
            self.bus,
            self.device,
            self.ep,
            self.kind.name(),
            self.dir.arrow()
        );
        if let Some(st) = self.setup {
            let mut extra = String::new();
            if self.is_hid() && matches!(st.b_request, 1 | 9) {
                extra = format!(
                    " report_type={} id={:#04x}",
                    report_type_name((st.w_value >> 8) as u8),
                    st.w_value & 0xff
                );
            }
            s.push_str(&format!(
                " {} rt={:#04x} req={:#04x} wValue={:#06x} wIndex={:#06x} wLength={}{}",
                self.req_name().unwrap_or_default(),
                st.bm_request_type,
                st.b_request,
                st.w_value,
                st.w_index,
                st.w_length,
                extra
            ));
        }
        if self.kind == Kind::Iso {
            s.push_str(&format!(" packets={}", self.iso_packets));
        } else {
            s.push_str(&format!(" len={} [{}]", self.data.len(), self.hex()));
        }
        s
    }
}

pub fn report_type_name(t: u8) -> &'static str {
    match t {
        1 => "input",
        2 => "output",
        3 => "feature",
        _ => "?",
    }
}

pub fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 3);
    for (i, x) in b.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// One CSV field, quoted when it needs to be.
pub fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Hex for reading: four or more trailing zero bytes are shown as a count (`09 14 01 +34x00`).
pub fn hex_short(b: &[u8]) -> String {
    let zeros = b.iter().rev().take_while(|&&x| x == 0).count();
    if zeros < 4 {
        return hex(b);
    }
    let head = &b[..b.len() - zeros];
    if head.is_empty() {
        format!("+{zeros}x00")
    } else {
        format!("{} +{zeros}x00", hex(head))
    }
}
