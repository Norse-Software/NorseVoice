//! Reading pcapng (and classic pcap, as USBPcapCMD writes it) files and turning USBPcap / Linux usbmon packets into [`Transfer`]s.
//!
//! # Header layouts relied on
//!
//! All layouts below come from the public documentation of the two capture formats:
//! the USBPcap packet header description (<https://desowin.org/usbpcap/captureformat.html>) and
//! the Linux kernel's `Documentation/usb/usbmon.rst` (struct `usbmon_packet`).
//!
//! ## USBPcap, link type 249 (`LINKTYPE_USBPCAP`), always little endian
//!
//! ```text
//!  0  u16  headerLen      length of this header including transfer-specific part
//!  2  u64  irpId
//! 10  u32  status         USBD_STATUS
//! 14  u16  function       URB function
//! 16  u8   info           bit 0 set: PDO to FDO, i.e. a completion (device to host)
//! 17  u16  bus
//! 19  u16  device
//! 21  u8   endpoint       bit 7 set: IN
//! 22  u8   transfer       0 iso, 1 interrupt, 2 control, 3 bulk, 254 irp info
//! 23  u32  dataLength     payload bytes after the header
//! --- 27 bytes common header ---
//! 27  u8   stage          control only: 0 setup, 1 data, 2 status, 3 complete
//! 27  u32 startFrame, u32 numberOfPackets, u32 errorCount, then per-packet descriptors (iso)
//! ```
//!
//! The payload follows at `headerLen`. A control setup stage carries the 8 setup bytes as payload.
//! Two layouts occur. Older captures: setup, optional data stage (1), status (2). USBPcap 1.5
//! (seen in our own Windows captures): the setup packet carries the OUT data after the 8 setup
//! bytes, and a completion with stage 3 carries the IN data. A control transfer is emitted when
//! the status or complete stage is seen.
//!
//! ## Linux usbmon, link types 189 (`USB_LINUX`, 48 bytes) and 220 (`USB_LINUX_MMAPPED`, 64 bytes)
//!
//! Byte order is that of the capturing host (taken from the pcapng section header).
//!
//! ```text
//!  0  u64  id             URB tag, pairs a submit with its completion
//!  8  u8   type           'S' submit, 'C' completion, 'E' error
//!  9  u8   xfer_type      0 iso, 1 interrupt, 2 control, 3 bulk
//! 10  u8   epnum          bit 7 set: IN
//! 11  u8   devnum
//! 12  u16  busnum
//! 14  u8   flag_setup     0: setup packet present in the union
//! 15  u8   flag_data      '=' data present, otherwise a direction marker or error
//! 16  i64  ts_sec
//! 24  i32  ts_usec
//! 28  i32  status
//! 32  u32  length         URB data length
//! 36  u32  len_cap        bytes captured after the header
//! 40  [8]  setup packet (control) or iso summary
//! --- 48 bytes (link type 189); 220 adds ---
//! 48  i32  interval, 52 i32 start_frame, 56 u32 xfer_flags, 60 u32 ndesc
//! ```
//!
//! A control transfer is emitted at its completion: OUT data comes from the submit, IN data from
//! the completion. Non-control OUT transfers are emitted at submit, IN transfers at completion;
//! empty ones (polling timeouts) are dropped.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read};

use pcap_file::pcap::PcapReader;
use pcap_file::pcapng::blocks::interface_description::InterfaceDescriptionOption;
use pcap_file::pcapng::{Block, PcapNgReader};
use pcap_file::{DataLink, Endianness};

use crate::model::{Dir, Kind, Setup, Transfer};

/// Link types we understand.
const LT_USB_LINUX: u32 = 189;
const LT_USB_LINUX_MMAPPED: u32 = 220;
const LT_USBPCAP: u32 = 249;

/// Fields we pick up from device and configuration descriptors.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeviceInfo {
    pub vid: Option<u16>,
    pub pid: Option<u16>,
    pub bcd_device: Option<u16>,
    pub device_class: Option<u8>,
    pub interfaces: Vec<IfaceInfo>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct IfaceInfo {
    pub number: u8,
    pub alt: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// (address, attributes, wMaxPacketSize, bInterval)
    pub endpoints: Vec<(u8, u8, u16, u8)>,
    /// Length of the HID report descriptor announced in the HID descriptor, if any.
    pub hid_report_len: Option<u16>,
}

/// A fully read capture.
#[derive(Clone, Debug, Default)]
pub struct Capture {
    pub transfers: Vec<Transfer>,
    pub devices: BTreeMap<(u16, u16), DeviceInfo>,
    /// Link types seen, as numbers.
    pub link_types: Vec<u32>,
    pub packets: usize,
    /// Packets whose headers could not be parsed.
    pub skipped: usize,
    /// Set when the file ends in a damaged block (the capture tool was stopped hard).
    pub truncated: Option<String>,
    /// Absolute time of the first packet, seconds since the Unix epoch.
    pub first_epoch: Option<f64>,
}

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Pcap(String),
    NoUsb,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Pcap(e) => write!(f, "capture file: {e}"),
            Error::NoUsb => write!(
                f,
                "no USB interface (link type 249, 220 or 189) in this file"
            ),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

struct Pending {
    t: f64,
    setup: Setup,
    data: Vec<u8>,
    bus: u16,
    device: u16,
}

#[derive(Default)]
struct State {
    usbpcap: HashMap<(u16, u16), Pending>,
    usbmon: HashMap<u64, Pending>,
    out: Vec<Transfer>,
    skipped: usize,
}

/// Classic pcap magic numbers as they appear on disk (micro- and nanosecond, both byte orders).
const PCAP_MAGICS: [[u8; 4]; 4] = [
    [0xd4, 0xc3, 0xb2, 0xa1],
    [0xa1, 0xb2, 0xc3, 0xd4],
    [0x4d, 0x3c, 0xb2, 0xa1],
    [0xa1, 0xb2, 0x3c, 0x4d],
];

/// Turns packets of any supported link type into transfers on one clock.
#[derive(Default)]
struct Feed {
    st: State,
    /// Absolute time of the first packet, seconds since the Unix epoch.
    first_ts: Option<f64>,
}

impl Feed {
    fn packet(&mut self, lt: u32, ts: Option<f64>, data: &[u8], big: bool) {
        let t = match ts {
            Some(ts) => ts - *self.first_ts.get_or_insert(ts),
            None => 0.0,
        };
        match lt {
            LT_USBPCAP => parse_usbpcap(&mut self.st, t, data),
            LT_USB_LINUX => parse_usbmon(&mut self.st, t, data, 48, big),
            LT_USB_LINUX_MMAPPED => parse_usbmon(&mut self.st, t, data, 64, big),
            _ => {}
        }
    }
}

fn read_pcapng<R: Read>(r: R, feed: &mut Feed, cap: &mut Capture) -> Result<(), Error> {
    let mut reader = PcapNgReader::new(r).map_err(|e| Error::Pcap(e.to_string()))?;
    // interface id -> (link type, timestamp unit in seconds)
    let mut ifaces: Vec<(u32, f64)> = Vec::new();
    let mut big = matches!(reader.section().endianness, Endianness::Big);
    while let Some(block) = reader.next_block() {
        let block = match block {
            Ok(b) => b,
            Err(e) if cap.packets > 0 => {
                cap.truncated = Some(e.to_string());
                break;
            }
            Err(e) => return Err(Error::Pcap(e.to_string())),
        };
        match block {
            Block::SectionHeader(sh) => {
                ifaces.clear();
                big = matches!(sh.endianness, Endianness::Big);
            }
            Block::InterfaceDescription(idb) => {
                let lt = u32::from(idb.linktype);
                let mut unit = 1e-6;
                for o in &idb.options {
                    if let InterfaceDescriptionOption::IfTsResol(v) = o {
                        unit = if v & 0x80 != 0 {
                            2f64.powi(-i32::from(v & 0x7f))
                        } else {
                            10f64.powi(-i32::from(*v))
                        };
                    }
                }
                if !cap.link_types.contains(&lt) {
                    cap.link_types.push(lt);
                }
                ifaces.push((lt, unit));
            }
            Block::EnhancedPacket(p) => {
                cap.packets += 1;
                let Some(&(lt, unit)) = ifaces.get(p.interface_id as usize) else {
                    continue;
                };
                // pcap-file hands over the raw 64-bit counter as nanoseconds.
                let ts = p.timestamp.as_nanos() as f64 * unit;
                feed.packet(lt, Some(ts), &p.data, big);
            }
            Block::SimplePacket(p) => {
                cap.packets += 1;
                if let Some(&(lt, _)) = ifaces.first() {
                    feed.packet(lt, None, &p.data, big);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn read_pcap<R: Read>(r: R, feed: &mut Feed, cap: &mut Capture) -> Result<(), Error> {
    let mut reader = PcapReader::new(r).map_err(|e| Error::Pcap(e.to_string()))?;
    let header = reader.header();
    let lt = u32::from(header.datalink);
    let big = matches!(header.endianness, Endianness::Big);
    cap.link_types.push(lt);
    while let Some(p) = reader.next_packet() {
        let p = match p {
            Ok(p) => p,
            Err(e) if cap.packets > 0 => {
                cap.truncated = Some(e.to_string());
                break;
            }
            Err(e) => return Err(Error::Pcap(e.to_string())),
        };
        cap.packets += 1;
        feed.packet(lt, Some(p.timestamp.as_secs_f64()), &p.data, big);
    }
    Ok(())
}

impl Capture {
    /// Reads a capture file (pcapng, or classic pcap as written by USBPcapCMD) from disk.
    pub fn open(path: &std::path::Path) -> Result<Capture, Error> {
        let f = std::fs::File::open(path)?;
        Capture::from_reader(f)
    }

    /// Reads pcapng or classic pcap data from any reader; the format is told by the magic number.
    ///
    /// A file that ends in a damaged block (a capture tool that was killed) is read up to that
    /// block: [`Capture::truncated`] then holds the error.
    pub fn from_reader<R: Read>(r: R) -> Result<Capture, Error> {
        let mut r = BufReader::new(r);
        let head = r.fill_buf()?;
        let magic = head.get(..4).map(|m| [m[0], m[1], m[2], m[3]]);
        let mut feed = Feed::default();
        let mut cap = Capture::default();
        match magic {
            Some([0x0a, 0x0d, 0x0d, 0x0a]) => read_pcapng(r, &mut feed, &mut cap)?,
            Some(m) if PCAP_MAGICS.contains(&m) => read_pcap(r, &mut feed, &mut cap)?,
            _ => return Err(Error::Pcap("not a pcapng or pcap file".into())),
        }
        if !cap
            .link_types
            .iter()
            .any(|l| matches!(*l, LT_USB_LINUX | LT_USB_LINUX_MMAPPED | LT_USBPCAP))
        {
            return Err(Error::NoUsb);
        }
        let mut st = feed.st;
        cap.first_epoch = feed.first_ts;
        // Control transfers that never completed are kept (setup only), in time order.
        let leftovers: Vec<Pending> = st
            .usbpcap
            .drain()
            .map(|(_, v)| v)
            .chain(st.usbmon.drain().map(|(_, v)| v))
            .collect();
        for p in leftovers {
            st.out.push(control_transfer(&p));
        }
        cap.skipped = st.skipped;
        let mut transfers = st.out;
        transfers.sort_by(|a, b| a.t.total_cmp(&b.t));
        for (i, t) in transfers.iter_mut().enumerate() {
            t.idx = i;
        }
        cap.transfers = transfers;
        cap.learn();
        Ok(cap)
    }

    /// Learns devices and interface classes from descriptor traffic, then resolves the
    /// interface class of every class request.
    fn learn(&mut self) {
        let mut classes: HashMap<(u16, u16, u8), u8> = HashMap::new();
        for t in &self.transfers {
            let Some(s) = t.setup else { continue };
            if !(s.is_in()
                && s.b_request == 6
                && s.req_type() == crate::model::ReqType::Standard
                && s.recipient() == 0)
            {
                continue;
            }
            let dev = self.devices.entry((t.bus, t.device)).or_default();
            match s.descriptor_type() {
                1 if t.data.len() >= 18 && t.data[1] == 1 => {
                    dev.device_class = Some(t.data[4]);
                    dev.vid = Some(u16::from_le_bytes([t.data[8], t.data[9]]));
                    dev.pid = Some(u16::from_le_bytes([t.data[10], t.data[11]]));
                    dev.bcd_device = Some(u16::from_le_bytes([t.data[12], t.data[13]]));
                }
                2 if t.data.len() > 9 && t.data[1] == 2 => {
                    // A longer read supersedes a shorter one.
                    let ifs = parse_config(&t.data);
                    if ifs.len() >= dev.interfaces.len() {
                        dev.interfaces = ifs;
                    }
                }
                _ => {}
            }
        }
        for (&(b, d), dev) in &self.devices {
            for i in &dev.interfaces {
                classes.entry((b, d, i.number)).or_insert(i.class);
            }
        }
        for t in &mut self.transfers {
            if let Some(s) = t.setup
                && s.recipient() == 1
                && s.req_type() == crate::model::ReqType::Class
            {
                t.class = classes.get(&(t.bus, t.device, s.interface())).copied();
            }
        }
    }
}

/// Walks a configuration descriptor blob (possibly truncated).
pub fn parse_config(d: &[u8]) -> Vec<IfaceInfo> {
    let mut out: Vec<IfaceInfo> = Vec::new();
    let mut p = 0;
    while p + 2 <= d.len() {
        let len = d[p] as usize;
        if len < 2 || p + len > d.len() {
            break;
        }
        let b = &d[p..p + len];
        match b[1] {
            4 if len >= 9 => out.push(IfaceInfo {
                number: b[2],
                alt: b[3],
                class: b[5],
                subclass: b[6],
                protocol: b[7],
                endpoints: Vec::new(),
                hid_report_len: None,
            }),
            5 if len >= 7 => {
                if let Some(i) = out.last_mut() {
                    i.endpoints
                        .push((b[2], b[3], u16::from_le_bytes([b[4], b[5]]), b[6]));
                }
            }
            0x21 if len >= 9 => {
                // HID descriptor: first class descriptor is normally the report descriptor.
                if let Some(i) = out.last_mut() {
                    i.hid_report_len = Some(u16::from_le_bytes([b[7], b[8]]));
                }
            }
            _ => {}
        }
        p += len;
    }
    out
}

fn blank(t: f64, bus: u16, device: u16, ep: u8, kind: Kind) -> Transfer {
    Transfer {
        idx: 0,
        t,
        bus,
        device,
        ep,
        dir: if ep & 0x80 != 0 { Dir::In } else { Dir::Out },
        kind,
        setup: None,
        class: None,
        data: Vec::new(),
        iso_packets: 0,
    }
}

fn control_transfer(p: &Pending) -> Transfer {
    let ep = if p.setup.is_in() { 0x80 } else { 0x00 };
    let mut t = blank(p.t, p.bus, p.device, ep, Kind::Control);
    t.setup = Some(p.setup);
    t.data = p.data.clone();
    t
}

fn kind_from(n: u8) -> Option<Kind> {
    match n {
        0 => Some(Kind::Iso),
        1 => Some(Kind::Interrupt),
        2 => Some(Kind::Control),
        3 => Some(Kind::Bulk),
        _ => None,
    }
}

fn parse_usbpcap(st: &mut State, t: f64, d: &[u8]) {
    if d.len() < 27 {
        st.skipped += 1;
        return;
    }
    let hlen = u16::from_le_bytes([d[0], d[1]]) as usize;
    if hlen < 27 || hlen > d.len() {
        st.skipped += 1;
        return;
    }
    let info = d[16];
    let completion = info & 1 != 0;
    let bus = u16::from_le_bytes([d[17], d[18]]);
    let device = u16::from_le_bytes([d[19], d[20]]);
    let ep = d[21];
    let transfer = d[22];
    let payload = &d[hlen..];
    if transfer == 254 {
        return;
    }
    if transfer == 2 {
        if hlen < 28 {
            st.skipped += 1;
            return;
        }
        let key = (bus, device);
        match d[27] {
            0 => {
                if completion {
                    return;
                }
                let Some(setup) = Setup::parse(payload) else {
                    st.skipped += 1;
                    return;
                };
                // USBPcap 1.5 puts the OUT data stage right after the 8 setup bytes.
                let data = if setup.is_in() {
                    Vec::new()
                } else {
                    payload[8..].to_vec()
                };
                // A new setup replaces an unfinished one for the same device.
                if let Some(old) = st.usbpcap.insert(
                    key,
                    Pending {
                        t,
                        setup,
                        data,
                        bus,
                        device,
                    },
                ) {
                    st.out.push(control_transfer(&old));
                }
            }
            1 => {
                if let Some(p) = st.usbpcap.get_mut(&key)
                    && !payload.is_empty()
                {
                    p.data = payload.to_vec();
                }
            }
            stage => {
                if let Some(mut p) = st.usbpcap.remove(&key) {
                    // Stage 3 (complete, USBPcap 1.5) carries the IN data stage.
                    if stage == 3 && p.setup.is_in() && !payload.is_empty() {
                        p.data = payload.to_vec();
                    }
                    st.out.push(control_transfer(&p));
                }
            }
        }
        return;
    }
    let Some(kind) = kind_from(transfer) else {
        st.skipped += 1;
        return;
    };
    let dir_in = ep & 0x80 != 0;
    if kind == Kind::Iso {
        if hlen < 39 || dir_in != completion {
            return;
        }
        let mut tr = blank(t, bus, device, ep, kind);
        tr.iso_packets = u32::from_le_bytes([d[31], d[32], d[33], d[34]]);
        st.out.push(tr);
        return;
    }
    if dir_in != completion || payload.is_empty() {
        return;
    }
    let mut tr = blank(t, bus, device, ep, kind);
    tr.data = payload.to_vec();
    st.out.push(tr);
}

fn parse_usbmon(st: &mut State, t0: f64, d: &[u8], hdr: usize, big: bool) {
    if d.len() < hdr {
        st.skipped += 1;
        return;
    }
    let u16_at = |o: usize| {
        let b = [d[o], d[o + 1]];
        if big {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        }
    };
    let u32_at = |o: usize| {
        let b = [d[o], d[o + 1], d[o + 2], d[o + 3]];
        if big {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        }
    };
    let u64_at = |o: usize| {
        let mut b = [0u8; 8];
        b.copy_from_slice(&d[o..o + 8]);
        if big {
            u64::from_be_bytes(b)
        } else {
            u64::from_le_bytes(b)
        }
    };
    let id = u64_at(0);
    let typ = d[8];
    let Some(kind) = kind_from(d[9]) else {
        st.skipped += 1;
        return;
    };
    let ep = d[10];
    let device = u16::from(d[11]);
    let bus = u16_at(12);
    let flag_setup = d[14];
    let flag_data = d[15];
    let cap_len = u32_at(36) as usize;
    let payload_all = &d[hdr..];
    let payload = &payload_all[..cap_len.min(payload_all.len())];
    let has_data = flag_data == b'=' && !payload.is_empty();
    let dir_in = ep & 0x80 != 0;
    // The time base comes from the pcapng timestamp, not from ts_sec/ts_usec, so that both
    // link types and USBPcap share one clock.
    let t = t0;
    if kind == Kind::Control {
        match typ {
            b'S' => {
                if flag_setup != 0 {
                    return;
                }
                let Some(setup) = Setup::parse(&d[40..48]) else {
                    return;
                };
                let data = if has_data && !dir_in {
                    payload.to_vec()
                } else {
                    Vec::new()
                };
                st.usbmon.insert(
                    id,
                    Pending {
                        t,
                        setup,
                        data,
                        bus,
                        device,
                    },
                );
            }
            b'C' | b'E' => {
                if let Some(mut p) = st.usbmon.remove(&id) {
                    if has_data && dir_in {
                        p.data = payload.to_vec();
                    }
                    st.out.push(control_transfer(&p));
                }
            }
            _ => {}
        }
        return;
    }
    if kind == Kind::Iso {
        if typ == b'C' && dir_in || typ == b'S' && !dir_in {
            let mut tr = blank(t, bus, device, ep, kind);
            tr.iso_packets = if hdr >= 64 { u32_at(60).max(1) } else { 1 };
            st.out.push(tr);
        }
        return;
    }
    let emit = (typ == b'S' && !dir_in) || (typ == b'C' && dir_in);
    if emit && has_data {
        let mut tr = blank(t, bus, device, ep, kind);
        tr.data = payload.to_vec();
        st.out.push(tr);
    }
}

/// Maps a [`DataLink`] to the raw number (helper for tests and the summary).
pub fn link_number(d: DataLink) -> u32 {
    u32::from(d)
}

pub fn link_name(n: u32) -> &'static str {
    match n {
        LT_USB_LINUX => "USB_LINUX (usbmon 189)",
        LT_USB_LINUX_MMAPPED => "USB_LINUX_MMAPPED (usbmon 220)",
        LT_USBPCAP => "USBPCAP (249)",
        _ => "other",
    }
}
