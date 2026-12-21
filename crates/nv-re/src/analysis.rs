//! Analysis on top of the normalised transfers: filters, summary, diff, sweep, fixtures.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::capture::{Capture, link_name};
use crate::model::{Dir, Kind, ReqType, Transfer, hex};

// ---------------------------------------------------------------- list filters

/// Filters for `list`.
#[derive(Clone, Debug, Default)]
pub struct Filter {
    pub device: Option<u16>,
    pub ep: Option<u8>,
    pub hid: bool,
    pub class: bool,
    pub from: Option<f64>,
    pub to: Option<f64>,
}

impl Filter {
    pub fn matches(&self, t: &Transfer) -> bool {
        self.device.is_none_or(|d| t.device == d)
            && self.ep.is_none_or(|e| t.ep == e)
            && (!self.hid || t.is_hid())
            && (!self.class || t.is_class())
            && self.from.is_none_or(|f| t.t >= f)
            && self.to.is_none_or(|x| t.t <= x)
    }
}

pub fn list(cap: &Capture, f: &Filter) -> Vec<String> {
    cap.transfers
        .iter()
        .filter(|t| f.matches(t))
        .map(|t| t.line())
        .collect()
}

// ---------------------------------------------------------------- summary

pub fn summary(cap: &Capture) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "packets: {}  transfers: {}  skipped: {}\n",
        cap.packets,
        cap.transfers.len(),
        cap.skipped
    ));
    let lts: Vec<&str> = cap.link_types.iter().map(|l| link_name(*l)).collect();
    s.push_str(&format!("link types: {}\n", lts.join(", ")));
    if let Some(last) = cap.transfers.last() {
        s.push_str(&format!("duration: {:.3} s\n", last.t));
    }
    if let Some(e) = &cap.truncated {
        s.push_str(&format!(
            "warning: the file ends in a damaged block (capture stopped hard?), read up to it: {e}\n"
        ));
    }

    let mut seen: BTreeSet<(u16, u16)> = cap.devices.keys().copied().collect();
    for t in &cap.transfers {
        seen.insert((t.bus, t.device));
    }
    s.push_str("\ndevices:\n");
    for (b, d) in &seen {
        let info = cap.devices.get(&(*b, *d));
        match info.and_then(|i| i.vid.zip(i.pid)) {
            Some((v, p)) => {
                let bcd = info
                    .and_then(|i| i.bcd_device)
                    .map(|x| format!(" bcdDevice={:x}.{:02x}", x >> 8, x & 0xff))
                    .unwrap_or_default();
                s.push_str(&format!("  {b}.{d}  {v:04x}:{p:04x}{bcd}\n"));
            }
            None => s.push_str(&format!("  {b}.{d}  (no device descriptor in capture)\n")),
        }
        if let Some(i) = info {
            for ifc in &i.interfaces {
                let hid = ifc
                    .hid_report_len
                    .map(|n| format!(" hid_report_desc_len={n}"))
                    .unwrap_or_default();
                s.push_str(&format!(
                    "      interface {} alt {} class {:#04x}/{:#04x}/{:#04x}{}\n",
                    ifc.number, ifc.alt, ifc.class, ifc.subclass, ifc.protocol, hid
                ));
                for (a, attr, mps, iv) in &ifc.endpoints {
                    s.push_str(&format!(
                        "          ep {a:#04x} attr {attr:#04x} maxpkt {mps} interval {iv}\n"
                    ));
                }
            }
        }
    }

    // device, ep, kind -> (count, bytes)
    let mut counts: BTreeMap<(u16, u16, u8, &'static str), (usize, usize)> = BTreeMap::new();
    for t in &cap.transfers {
        let e = counts
            .entry((t.bus, t.device, t.ep, t.kind.name()))
            .or_default();
        e.0 += 1;
        e.1 += t.data.len();
    }
    s.push_str("\ntransfers per endpoint:\n");
    s.push_str("  dev    ep     type       count     bytes\n");
    for ((b, d, ep, k), (n, bytes)) in counts {
        s.push_str(&format!(
            "  {b}.{d:<4} {ep:#04x}   {k:<9} {n:>7} {bytes:>9}\n"
        ));
    }
    s
}

// ---------------------------------------------------------------- keys and diff

/// Identity of a "register": what is being addressed, without the value bytes.
/// Standard requests and isochronous audio have no key.
pub fn key_of(t: &Transfer) -> Option<String> {
    match (t.kind, t.setup) {
        (Kind::Control, Some(s)) => {
            if s.req_type() == ReqType::Standard {
                return None;
            }
            Some(format!(
                "{} {} rt={:#04x} req={:#04x} wValue={:#06x} wIndex={:#06x}",
                t.dir.arrow(),
                t.req_name().unwrap_or_default(),
                s.bm_request_type,
                s.b_request,
                s.w_value,
                s.w_index
            ))
        }
        (Kind::Interrupt | Kind::Bulk, _) => Some(format!(
            "{} ep{:#04x} id={}",
            t.dir.arrow(),
            t.ep,
            t.data
                .first()
                .map(|b| format!("{b:#04x}"))
                .unwrap_or_else(|| "-".into())
        )),
        _ => None,
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct DiffResult {
    /// (key, payload) seen only in the first session.
    pub only_a: Vec<(String, Vec<u8>)>,
    pub only_b: Vec<(String, Vec<u8>)>,
    /// Number of (key, payload) pairs present in both.
    pub common: usize,
}

fn payload_sets(cap: &Capture, device: Option<u16>) -> BTreeMap<String, BTreeSet<Vec<u8>>> {
    let mut m: BTreeMap<String, BTreeSet<Vec<u8>>> = BTreeMap::new();
    for t in &cap.transfers {
        if device.is_some_and(|d| t.device != d) {
            continue;
        }
        if let Some(k) = key_of(t) {
            m.entry(k).or_default().insert(t.data.clone());
        }
    }
    m
}

pub fn diff(a: &Capture, b: &Capture, device: Option<u16>) -> DiffResult {
    let sa = payload_sets(a, device);
    let sb = payload_sets(b, device);
    let mut r = DiffResult::default();
    let empty = BTreeSet::new();
    let keys: BTreeSet<&String> = sa.keys().chain(sb.keys()).collect();
    for k in keys {
        let pa = sa.get(k).unwrap_or(&empty);
        let pb = sb.get(k).unwrap_or(&empty);
        for p in pa.difference(pb) {
            r.only_a.push((k.clone(), p.clone()));
        }
        for p in pb.difference(pa) {
            r.only_b.push((k.clone(), p.clone()));
        }
        r.common += pa.intersection(pb).count();
    }
    r
}

pub fn format_diff(r: &DiffResult) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "{} payloads in both, {} only in A, {} only in B\n",
        r.common,
        r.only_a.len(),
        r.only_b.len()
    ));
    for (k, p) in &r.only_a {
        s.push_str(&format!("< {k}  [{}]\n", hex(p)));
    }
    for (k, p) in &r.only_b {
        s.push_str(&format!("> {k}  [{}]\n", hex(p)));
    }
    s
}

// ---------------------------------------------------------------- sweep

/// One timed action from the sidecar file.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Action {
    /// Seconds from the start of the capture (first packet).
    pub t: f64,
    pub what: String,
    #[serde(default)]
    pub value: Option<toml::Value>,
}

/// Sidecar log written by hand while recording; see `docs/CAPTURING.md`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Sidecar {
    #[serde(default)]
    pub meta: toml::Table,
    #[serde(default)]
    pub action: Vec<Action>,
}

fn meta_f64(meta: &toml::Table, key: &str) -> Option<f64> {
    match meta.get(key) {
        Some(toml::Value::Float(f)) => Some(*f),
        Some(toml::Value::Integer(i)) => Some(*i as f64),
        _ => None,
    }
}

/// Largest clock difference (seconds) between `meta.t0_epoch` and the first packet that is
/// believed. Anything larger means one of the clocks was wrong, and `t_offset` is used instead.
pub const MAX_EPOCH_OFFSET: f64 = 120.0;

impl Sidecar {
    /// Parses a sidecar. A UTF-8 byte order mark (Windows editors write one) is ignored.
    pub fn parse(text: &str) -> Result<Sidecar, String> {
        toml::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())
    }

    /// Reads and parses a sidecar file.
    pub fn read(path: &std::path::Path) -> Result<Sidecar, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Sidecar::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// `meta.t_offset` (seconds) is added to every action time: the delay between
    /// starting the capture and starting the clock the log is based on.
    pub fn offset(&self) -> f64 {
        meta_f64(&self.meta, "t_offset").unwrap_or(0.0)
    }

    /// The offset for this capture. When the sidecar has `meta.t0_epoch` (the moment the clock
    /// started, Unix seconds, written by the Windows capture script) and the capture knows the
    /// absolute time of its first packet, the offset is `t0_epoch - first packet`. Otherwise
    /// `meta.t_offset`.
    pub fn offset_for(&self, cap: &Capture) -> f64 {
        match (meta_f64(&self.meta, "t0_epoch"), cap.first_epoch) {
            (Some(t0), Some(first)) if (t0 - first).abs() <= MAX_EPOCH_OFFSET => t0 - first,
            _ => self.offset(),
        }
    }

    /// `meta.window` (seconds): how long after an action its writes may come. The Windows
    /// script writes it, since there the action is logged just before it is done.
    pub fn window(&self) -> Option<f64> {
        meta_f64(&self.meta, "window")
    }

    /// A text field from `[meta]`.
    pub fn meta_str(&self, key: &str) -> Option<&str> {
        self.meta.get(key).and_then(|v| v.as_str())
    }
}

impl Action {
    /// The value as text ("" when there is none). Strings lose their quotes.
    pub fn value_text(&self) -> String {
        self.value
            .as_ref()
            .map(|v| match v {
                toml::Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SweepRow {
    pub t: f64,
    pub what: String,
    pub value: String,
    /// None when the action produced no host writes.
    pub key: Option<String>,
    pub prev: Option<Vec<u8>>,
    pub new: Vec<u8>,
    /// (offset, old, new); old is None past the end of the previous payload.
    pub changed: Vec<(usize, Option<u8>, u8)>,
}

/// A host write: control, interrupt or bulk OUT.
pub fn is_write(t: &Transfer) -> bool {
    t.dir == Dir::Out && matches!(t.kind, Kind::Control | Kind::Interrupt | Kind::Bulk)
}

/// Aligns host writes to actions. A write belongs to an action when it falls in
/// `[t, min(next action t, t + window))`. For every register written in the window the last
/// payload is compared with the last payload seen before the window.
pub fn sweep(
    transfers: &[Transfer],
    actions: &[Action],
    offset: f64,
    window: f64,
    device: Option<u16>,
) -> Vec<SweepRow> {
    let mut acts: Vec<&Action> = actions.iter().collect();
    acts.sort_by(|a, b| a.t.total_cmp(&b.t));
    let writes: Vec<(&Transfer, String)> = transfers
        .iter()
        .filter(|t| is_write(t) && device.is_none_or(|d| t.device == d))
        .filter_map(|t| key_of(t).map(|k| (t, k)))
        .collect();
    let mut last: HashMap<String, Vec<u8>> = HashMap::new();
    let mut pos = 0;
    let mut rows = Vec::new();
    for (i, a) in acts.iter().enumerate() {
        let start = a.t + offset;
        let mut end = start + window;
        if let Some(n) = acts.get(i + 1) {
            end = end.min(n.t + offset);
        }
        while pos < writes.len() && writes[pos].0.t < start {
            last.insert(writes[pos].1.clone(), writes[pos].0.data.clone());
            pos += 1;
        }
        let mut in_window: Vec<(String, Vec<u8>)> = Vec::new();
        let mut p = pos;
        while p < writes.len() && writes[p].0.t < end {
            let (t, k) = &writes[p];
            if let Some(e) = in_window.iter_mut().find(|(kk, _)| kk == k) {
                e.1 = t.data.clone();
            } else {
                in_window.push((k.clone(), t.data.clone()));
            }
            p += 1;
        }
        let value = a.value_text();
        if in_window.is_empty() {
            rows.push(SweepRow {
                t: a.t,
                what: a.what.clone(),
                value,
                key: None,
                prev: None,
                new: Vec::new(),
                changed: Vec::new(),
            });
            continue;
        }
        for (k, new) in in_window {
            let prev = last.get(&k).cloned();
            let mut changed = Vec::new();
            if let Some(pv) = &prev {
                for (o, n) in new.iter().enumerate() {
                    match pv.get(o) {
                        Some(x) if x == n => {}
                        old => changed.push((o, old.copied(), *n)),
                    }
                }
            }
            last.insert(k.clone(), new.clone());
            rows.push(SweepRow {
                t: a.t,
                what: a.what.clone(),
                value: value.clone(),
                key: Some(k),
                prev,
                new,
                changed,
            });
        }
        // Writes inside the window were consumed above; skip them for the next action.
        while pos < writes.len() && writes[pos].0.t < end {
            pos += 1;
        }
    }
    rows
}

pub fn format_sweep(rows: &[SweepRow]) -> String {
    let mut s = String::new();
    s.push_str("    t      action                          value      register / changed bytes\n");
    for r in rows {
        let head = format!("{:>7.2}  {:<30}  {:<9}", r.t, r.what, r.value);
        match &r.key {
            None => s.push_str(&format!("{head}  (no host writes in window)\n")),
            Some(k) => {
                let ch = match (&r.prev, r.changed.is_empty()) {
                    (None, _) => format!("first write [{}]", hex(&r.new)),
                    (Some(_), true) => format!("unchanged [{}]", hex(&r.new)),
                    (Some(_), false) => r
                        .changed
                        .iter()
                        .map(|(o, old, new)| match old {
                            Some(x) => format!("[{o}] {x:02x}->{new:02x}"),
                            None => format!("[{o}] --->{new:02x}"),
                        })
                        .collect::<Vec<_>>()
                        .join("  "),
                };
                s.push_str(&format!("{head}  {k}\n{:>57}{ch}\n", ""));
            }
        }
    }
    s
}

// ---------------------------------------------------------------- fixtures

#[derive(Debug, Default, Serialize)]
pub struct Dropped {
    pub string_descriptors: usize,
    pub too_large: usize,
    pub not_relevant: usize,
}

#[derive(Debug, Serialize)]
pub struct FixtureTransfer {
    pub t: f64,
    pub device: u16,
    pub ep: u8,
    pub kind: &'static str,
    pub dir: Dir,
    pub setup: Option<crate::model::Setup>,
    pub name: Option<String>,
    pub data_hex: String,
}

#[derive(Debug, Serialize)]
pub struct Fixture {
    pub format: &'static str,
    pub max_payload_bytes: usize,
    pub transfers: Vec<FixtureTransfer>,
    pub dropped: Dropped,
}

/// Builds a scrubbed fixture: class/vendor control transfers, interrupt transfers and the
/// device, configuration and HID report descriptors. String descriptors (serial numbers) and
/// payloads over `max_bytes` (firmware blobs) are dropped and counted.
pub fn export_fixture(cap: &Capture, device: Option<u16>, max_bytes: usize) -> Fixture {
    let mut dropped = Dropped::default();
    let mut out = Vec::new();
    for t in &cap.transfers {
        if device.is_some_and(|d| t.device != d) {
            continue;
        }
        if t.is_string_descriptor() {
            dropped.string_descriptors += 1;
            continue;
        }
        let wanted = match (t.kind, t.setup) {
            (Kind::Interrupt, _) => true,
            (Kind::Control, Some(s)) => match s.req_type() {
                ReqType::Standard => {
                    s.b_request == 6 && matches!(s.descriptor_type(), 1 | 2 | 0x21 | 0x22)
                }
                ReqType::Class | ReqType::Vendor => true,
                ReqType::Reserved => false,
            },
            _ => false,
        };
        if !wanted {
            dropped.not_relevant += 1;
            continue;
        }
        if t.data.len() > max_bytes {
            dropped.too_large += 1;
            continue;
        }
        out.push(FixtureTransfer {
            t: t.t,
            device: t.device,
            ep: t.ep,
            kind: t.kind.name(),
            dir: t.dir,
            setup: t.setup,
            name: t.req_name(),
            data_hex: t.hex(),
        });
    }
    Fixture {
        format: "norse-voice-fixture-1",
        max_payload_bytes: max_bytes,
        transfers: out,
        dropped,
    }
}
