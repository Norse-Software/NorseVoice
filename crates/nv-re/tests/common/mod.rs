//! Synthetic captures written with pcap-file into a temp dir, shared by the test files.
#![allow(dead_code)]

use std::borrow::Cow;
use std::path::Path;
use std::time::Duration;

use nv_re::capture::Capture;
use pcap_file::DataLink;
use pcap_file::pcapng::PcapNgWriter;
use pcap_file::pcapng::blocks::enhanced_packet::EnhancedPacketBlock;
use pcap_file::pcapng::blocks::interface_description::{
    InterfaceDescriptionBlock, InterfaceDescriptionOption,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fmt {
    UsbPcap,
    /// USBPcap 1.5: OUT data follows the setup bytes, IN data arrives with stage 3 (complete).
    UsbPcap15,
    Usbmon189,
    Usbmon220,
}

#[derive(Clone)]
pub enum Op {
    Control {
        t: f64,
        setup: [u8; 8],
        data: Vec<u8>,
    },
    IntrIn {
        t: f64,
        ep: u8,
        data: Vec<u8>,
    },
    IntrOut {
        t: f64,
        ep: u8,
        data: Vec<u8>,
    },
}

/// Absolute time (Unix seconds) of t = 0 in the written files.
pub const BASE: f64 = 1_700_000_000.0;

pub const DEV: u8 = 5;
pub const BUS: u16 = 3;

pub fn usbpcap(info: u8, ep: u8, transfer: u8, stage: Option<u8>, payload: &[u8]) -> Vec<u8> {
    let hlen: u16 = if stage.is_some() { 28 } else { 27 };
    let mut p = Vec::new();
    p.extend(hlen.to_le_bytes());
    p.extend(1u64.to_le_bytes());
    p.extend(0u32.to_le_bytes());
    p.extend(0u16.to_le_bytes());
    p.push(info);
    p.extend(BUS.to_le_bytes());
    p.extend(u16::from(DEV).to_le_bytes());
    p.push(ep);
    p.push(transfer);
    p.extend((payload.len() as u32).to_le_bytes());
    if let Some(s) = stage {
        p.push(s);
    }
    p.extend(payload);
    p
}

pub fn usbmon(
    fmt: Fmt,
    typ: u8,
    id: u64,
    xfer: u8,
    ep: u8,
    setup: Option<[u8; 8]>,
    data: &[u8],
) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend(id.to_le_bytes());
    p.push(typ);
    p.push(xfer);
    p.push(ep);
    p.push(DEV);
    p.extend(BUS.to_le_bytes());
    p.push(if setup.is_some() { 0 } else { b'-' });
    p.push(if data.is_empty() { b'<' } else { b'=' });
    p.extend(0i64.to_le_bytes());
    p.extend(0i32.to_le_bytes());
    p.extend(0i32.to_le_bytes());
    p.extend((data.len() as u32).to_le_bytes());
    p.extend((data.len() as u32).to_le_bytes());
    p.extend(setup.unwrap_or([0; 8]));
    if fmt == Fmt::Usbmon220 {
        p.extend([0u8; 16]);
    }
    p.extend(data);
    p
}

pub fn packets(fmt: Fmt, ops: &[Op]) -> Vec<(f64, Vec<u8>)> {
    let mut out = Vec::new();
    for (n, op) in ops.iter().enumerate() {
        let id = n as u64 + 1;
        match op {
            Op::Control { t, setup, data } => {
                let is_in = setup[0] & 0x80 != 0;
                let ep = if is_in { 0x80 } else { 0 };
                match fmt {
                    Fmt::UsbPcap => {
                        out.push((*t, usbpcap(0, ep, 2, Some(0), setup)));
                        if !data.is_empty() {
                            out.push((*t, usbpcap(u8::from(is_in), ep, 2, Some(1), data)));
                        }
                        out.push((*t + 0.001, usbpcap(1, ep, 2, Some(2), &[])));
                    }
                    Fmt::UsbPcap15 => {
                        let mut sub = setup.to_vec();
                        if !is_in {
                            sub.extend(data);
                        }
                        out.push((*t, usbpcap(0, ep, 2, Some(0), &sub)));
                        let done = if is_in { &data[..] } else { &[][..] };
                        out.push((*t + 0.001, usbpcap(1, ep, 2, Some(3), done)));
                    }
                    _ => {
                        let sub = if is_in { &[][..] } else { &data[..] };
                        out.push((*t, usbmon(fmt, b'S', id, 2, ep, Some(*setup), sub)));
                        let sub = if is_in { &data[..] } else { &[][..] };
                        out.push((*t + 0.001, usbmon(fmt, b'C', id, 2, ep, None, sub)));
                    }
                }
            }
            Op::IntrIn { t, ep, data } => match fmt {
                Fmt::UsbPcap | Fmt::UsbPcap15 => out.push((*t, usbpcap(1, *ep, 1, None, data))),
                _ => out.push((*t, usbmon(fmt, b'C', id, 1, *ep, None, data))),
            },
            Op::IntrOut { t, ep, data } => match fmt {
                Fmt::UsbPcap | Fmt::UsbPcap15 => out.push((*t, usbpcap(0, *ep, 1, None, data))),
                _ => out.push((*t, usbmon(fmt, b'S', id, 1, *ep, None, data))),
            },
        }
    }
    out
}

pub fn write(path: &Path, fmt: Fmt, ops: &[Op]) {
    let lt = match fmt {
        Fmt::UsbPcap | Fmt::UsbPcap15 => DataLink::USBPCAP,
        Fmt::Usbmon189 => DataLink::USB_LINUX,
        Fmt::Usbmon220 => DataLink::USB_LINUX_MMAPPED,
    };
    let f = std::fs::File::create(path).unwrap();
    let mut w = PcapNgWriter::new(f).unwrap();
    let mut idb = InterfaceDescriptionBlock::new(lt, 65535);
    idb.options.push(InterfaceDescriptionOption::IfTsResol(9));
    w.write_pcapng_block(idb).unwrap();
    // Offset the clock so that "seconds since first packet" is exercised.
    let base = BASE;
    for (t, data) in packets(fmt, ops) {
        let ts = Duration::from_secs_f64(base + t);
        w.write_pcapng_block(EnhancedPacketBlock {
            interface_id: 0,
            timestamp: ts,
            original_len: data.len() as u32,
            data: Cow::Owned(data),
            options: vec![],
        })
        .unwrap();
    }
}

pub fn setup(rt: u8, req: u8, value: u16, index: u16, len: u16) -> [u8; 8] {
    let mut s = [rt, req, 0, 0, 0, 0, 0, 0];
    s[2..4].copy_from_slice(&value.to_le_bytes());
    s[4..6].copy_from_slice(&index.to_le_bytes());
    s[6..8].copy_from_slice(&len.to_le_bytes());
    s
}

pub fn device_desc() -> Vec<u8> {
    vec![
        18, 1, 0x00, 0x02, 0xef, 2, 1, 64, 0xf7, 0x19, 0x4a, 0x00, 0x19, 0x01, 1, 2, 3, 1,
    ]
}

pub fn config_desc() -> Vec<u8> {
    let mut c = vec![9, 2, 0, 0, 2, 1, 0, 0x80, 50];
    // interface 0: audio control (class 1)
    c.extend([9, 4, 0, 0, 0, 1, 1, 0, 0]);
    // interface 3: HID with one interrupt IN endpoint
    c.extend([9, 4, 3, 0, 1, 3, 0, 0, 0]);
    c.extend([9, 0x21, 0x11, 0x01, 0, 1, 0x22, 0x40, 0x00]);
    c.extend([7, 5, 0x81, 3, 64, 0, 4]);
    let total = c.len() as u16;
    c[2..4].copy_from_slice(&total.to_le_bytes());
    c
}

pub fn string_desc() -> Vec<u8> {
    // "SN123" as UTF-16LE
    let mut d = vec![12, 3];
    for ch in "SN123".chars() {
        d.extend([ch as u8, 0]);
    }
    d
}

pub fn scenario(third_byte: u8) -> Vec<Op> {
    vec![
        Op::Control {
            t: 0.0,
            setup: setup(0x80, 6, 0x0100, 0, 18),
            data: device_desc(),
        },
        Op::Control {
            t: 0.1,
            setup: setup(0x80, 6, 0x0200, 0, 255),
            data: config_desc(),
        },
        Op::Control {
            t: 0.2,
            setup: setup(0x80, 6, 0x0303, 0x0409, 255),
            data: string_desc(),
        },
        Op::Control {
            t: 1.0,
            setup: setup(0x21, 9, 0x0301, 3, 3),
            data: vec![1, 0x10, 0x20],
        },
        Op::IntrIn {
            t: 1.5,
            ep: 0x81,
            data: vec![1, 0xaa],
        },
        Op::Control {
            t: 2.0,
            setup: setup(0x21, 9, 0x0301, 3, 3),
            data: vec![1, 0x10, third_byte],
        },
        Op::Control {
            t: 3.0,
            setup: setup(0x21, 1, 0x0200, 0x0200, 2),
            data: vec![0x10, 0x00],
        },
        // A large vendor blob (firmware-like) that must not reach fixtures.
        Op::Control {
            t: 4.0,
            setup: setup(0x40, 0x30, 0, 0, 600),
            data: vec![0xee; 600],
        },
    ]
}

pub fn open_scenario(dir: &Path, fmt: Fmt, name: &str, ops: &[Op]) -> Capture {
    let p = dir.join(name);
    write(&p, fmt, ops);
    Capture::open(&p).unwrap()
}

pub const ALL: [Fmt; 4] = [Fmt::UsbPcap, Fmt::UsbPcap15, Fmt::Usbmon189, Fmt::Usbmon220];

/// Writes the same packets as a classic pcap file (as USBPcapCMD does), USBPcap link type.
pub fn write_pcap(path: &Path, ops: &[Op]) {
    use pcap_file::pcap::{PcapHeader, PcapPacket, PcapWriter};
    let f = std::fs::File::create(path).unwrap();
    let header = PcapHeader {
        datalink: DataLink::USBPCAP,
        ..Default::default()
    };
    let mut w = PcapWriter::with_header(f, header).unwrap();
    for (t, data) in packets(Fmt::UsbPcap, ops) {
        let ts = Duration::from_secs_f64(BASE + t);
        w.write_packet(&PcapPacket::new(ts, data.len() as u32, &data))
            .unwrap();
    }
}

/// A Wireless-Micro-like exchange: questions as SET_REPORT id 9, answers on interrupt 0x82.
pub fn qa_ops() -> Vec<Op> {
    let q = |t: f64, cmd: u8| Op::Control {
        t,
        setup: setup(0x21, 9, 0x0209, 3, 4),
        data: vec![9, cmd, 1, 0],
    };
    let a = |t: f64, cmd: u8, v: u8| Op::IntrIn {
        t,
        ep: 0x82,
        data: vec![0x0a, cmd, 0x41, v],
    };
    vec![
        Op::Control {
            t: 0.0,
            setup: setup(0x80, 6, 0x0100, 0, 18),
            data: device_desc(),
        },
        Op::Control {
            t: 0.05,
            setup: setup(0x80, 6, 0x0200, 0, 255),
            data: config_desc(),
        },
        // 1.0: answered after 4 ms.
        q(1.0, 0x3e),
        a(1.004, 0x3e, 0x10),
        // 2.0 and 2.001: two questions in a row, answered in order.
        q(2.0, 0x14),
        q(2.001, 0x3d),
        a(2.004, 0x14, 0x01),
        a(2.006, 0x3d, 0x00),
        // 3.0: never answered within the timeout; the answer at 3.4 is late.
        q(3.0, 0x3e),
        a(3.4, 0x3e, 0x10),
        // 5.0: answered by a different command byte.
        q(5.0, 0x3e),
        a(5.003, 0x14, 0x01),
        // 7.0: the device speaks on its own (a wheel press).
        a(7.0, 0x77, 0x01),
        // 8.0: an interrupt OUT question, answered.
        Op::IntrOut {
            t: 8.0,
            ep: 0x02,
            data: vec![9, 0x3e, 1, 0],
        },
        a(8.002, 0x3e, 0x0e),
        // 9.0: a class read on the HID interface carries its own answer.
        Op::Control {
            t: 9.0,
            setup: setup(0xa1, 1, 0x0101, 3, 2),
            data: vec![1, 0x42],
        },
    ]
}
