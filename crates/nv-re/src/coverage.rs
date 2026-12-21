//! `coverage`: the coverage table of a microphone's harvest plan (PodMic USB or NT-USB+), worked
//! out from a set of captures and sidecars, with the gaps.
//!
//! The plan follows the device in the file names (`podmicusb`, `ntusbplus`), or `--device`.
//! Recordings of two microphones are never mixed, just as two firmwares are not.
//!
//! Recordings are found by walking the given folders (folders named `discarded` are skipped).
//! A capture (`.pcapng` or `.pcap`) and a sidecar (`.toml`) with the same name are one recording.
//! The session code and firmware come from the file name
//! (`YYYYMMDD-HHMM_<device>_fw<version>_<app>_<code>_<description>`) or from `[meta]`.
//!
//! What can be told from the files alone:
//! * per session: are the microphone's descriptors there, how many HID writes, other writes and
//!   answers, and does that match what the plan expects (`podmic::Expect`);
//! * per setting: in which sessions it was logged, and how many distinct logged values had host
//!   writes in their window (`Sett` in chapter 8 needs 2 for a toggle, 3 for a choice, 5 for a
//!   slider).
//!
//! `Lest` and `Husket` need the analysis in chapter 7; here they only show whether the sessions
//! they need (for the PodMic USB W17/W18 and W20-W22) are in the set.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::analysis::{Sidecar, is_write, key_of};
use crate::capture::Capture;
use crate::pairs::is_question;
use crate::podmic::{self, NOT_IN_CENTRAL, Plan, SettingKind, VID, fw_from_bcd, is_drag_marker};

#[derive(Clone, Debug)]
pub struct CoverageOpts {
    /// Only recordings on this firmware.
    pub fw: Option<String>,
    /// Longest time after an action that its writes may come (bounded by the next action).
    /// `None`: the sidecar's `meta.window`, else 20 s.
    pub window: Option<f64>,
    pub vid: u16,
    /// The microphone's plan by its file-name spelling (`podmicusb`, `ntusbplus`). `None`: the
    /// one the file names say, else the PodMic USB's.
    pub device: Option<String>,
}

impl Default for CoverageOpts {
    fn default() -> Self {
        CoverageOpts {
            fw: None,
            window: None,
            vid: VID,
            device: None,
        }
    }
}

/// The default window when neither the option nor the sidecar sets one. It is bounded by the
/// next action anyway, and on the Windows day the clicks came 6–19 s after the log line.
pub const DEFAULT_WINDOW: f64 = 20.0;

/// One capture and/or sidecar.
#[derive(Clone, Debug, Default)]
pub struct Recording {
    /// File name without extension.
    pub stem: String,
    pub dir: PathBuf,
    pub capture: Option<PathBuf>,
    pub sidecar: Option<PathBuf>,
    pub code: Option<String>,
    pub fw: Option<String>,
    /// The microphone, when the file name names one we have a plan for.
    pub device: Option<String>,
}

/// What one recording showed.
#[derive(Clone, Debug, Default)]
pub struct RecordingCheck {
    pub stem: String,
    pub code: Option<String>,
    pub fw: Option<String>,
    /// Firmware as read from `bcdDevice` in the capture.
    pub capture_fw: Option<String>,
    pub has_capture: bool,
    pub has_sidecar: bool,
    pub descriptors: bool,
    pub hid_writes: usize,
    pub writes: usize,
    pub answers: usize,
    pub actions: usize,
    pub actions_with_writes: usize,
    /// Expectations from the plan that failed, and other warnings.
    pub problems: Vec<String>,
}

/// One row of the coverage table.
#[derive(Clone, Debug)]
pub struct Row {
    pub setting: &'static podmic::Setting,
    /// Sessions where the key was logged.
    pub logged_in: BTreeSet<String>,
    /// Distinct fixed-point values with host writes in their window.
    pub points: BTreeSet<String>,
    /// Distinct values logged at all (drag markers excluded).
    pub logged_values: BTreeSet<String>,
    pub drag: bool,
    pub not_in_central: bool,
    pub status: &'static str,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    /// The plan the captures were checked against (`None` only when it could not be chosen).
    pub plan: Option<&'static Plan>,
    pub recordings: Vec<RecordingCheck>,
    pub rows: Vec<Row>,
    /// Required sessions with no recording, plan order.
    pub missing: Vec<&'static str>,
    /// Firmware versions seen; more than one is an error unless filtered.
    pub firmwares: BTreeSet<String>,
    /// Keys logged that are neither settings nor known event keys.
    pub unknown_keys: BTreeSet<String>,
    pub errors: Vec<String>,
}

fn looks_like_code(s: &str) -> bool {
    let mut c = s.chars();
    matches!(c.next(), Some('W' | 'L'))
        && s.len() >= 2
        && s[1..].chars().all(|x| x.is_ascii_digit())
}

/// Code and firmware from a file name following the convention in `docs/CAPTURING.md`.
pub fn parse_name(stem: &str) -> (Option<String>, Option<String>) {
    let parts: Vec<&str> = stem.split('_').collect();
    let fw = parts
        .iter()
        .find_map(|p| p.strip_prefix("fw"))
        .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
        .map(str::to_string);
    let code = parts
        .iter()
        .skip(1)
        .find(|p| looks_like_code(p))
        .map(|p| p.to_string());
    (code, fw)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "discarded") {
                continue;
            }
            walk(&p, out)?;
        } else {
            out.push(p);
        }
    }
    Ok(())
}

/// The microphone in a file name (`<stamp>_<device>_fw...`), when we have a plan for it.
pub fn parse_device(stem: &str) -> Option<String> {
    let d = stem.split('_').nth(1)?;
    podmic::plan(d).map(|p| p.device.to_string())
}

/// Finds recordings under the given files and folders.
pub fn find(paths: &[PathBuf]) -> Result<Vec<Recording>, String> {
    let mut files = Vec::new();
    for p in paths {
        if p.is_dir() {
            walk(p, &mut files).map_err(|e| format!("{}: {e}", p.display()))?;
        } else if p.exists() {
            files.push(p.clone());
        } else {
            return Err(format!("{}: not found", p.display()));
        }
    }
    let mut recs: BTreeMap<(PathBuf, String), Recording> = BTreeMap::new();
    for f in files {
        let ext = f
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), "pcapng" | "pcap" | "toml") {
            continue;
        }
        let stem = f
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dir = f.parent().map(Path::to_path_buf).unwrap_or_default();
        let r = recs
            .entry((dir.clone(), stem.clone()))
            .or_insert_with(|| Recording {
                stem: stem.clone(),
                dir,
                ..Default::default()
            });
        if ext == "toml" {
            r.sidecar = Some(f);
        } else if r.capture.is_none() || ext == "pcapng" {
            r.capture = Some(f);
        }
    }
    let mut out: Vec<Recording> = recs.into_values().collect();
    for r in &mut out {
        let (code, fw) = parse_name(&r.stem);
        r.code = code;
        r.fw = fw;
        r.device = parse_device(&r.stem);
    }
    Ok(out)
}

/// Every logged action: (what, value, session code, had host writes in its window).
type Logged = Vec<(String, String, Option<String>, bool)>;

fn check_recording(
    r: &Recording,
    o: &CoverageOpts,
    plan: &Plan,
    logged: &mut Logged,
) -> RecordingCheck {
    let mut c = RecordingCheck {
        stem: r.stem.clone(),
        code: r.code.clone(),
        fw: r.fw.clone(),
        has_capture: r.capture.is_some(),
        has_sidecar: r.sidecar.is_some(),
        ..Default::default()
    };
    let side = match &r.sidecar {
        Some(p) => match Sidecar::read(p) {
            Ok(s) => Some(s),
            Err(e) => {
                c.problems.push(format!("sidecar unreadable: {e}"));
                None
            }
        },
        None => None,
    };
    if let Some(s) = &side {
        if let Some(code) = s.meta_str("session") {
            if c.code.as_deref().is_some_and(|x| x != code) {
                c.problems.push(format!(
                    "file name says {}, sidecar says {code}",
                    c.code.as_deref().unwrap_or("")
                ));
            }
            c.code = Some(code.to_string());
        }
        if let Some(fw) = s.meta_str("fw") {
            if c.fw.as_deref().is_some_and(|x| x != fw) {
                c.problems.push(format!(
                    "file name says fw {}, sidecar says {fw}",
                    c.fw.as_deref().unwrap_or("")
                ));
            }
            c.fw.get_or_insert_with(|| fw.to_string());
        }
        if let Some(dev) = s.meta_str("device")
            && dev != plan.device
        {
            c.problems.push(format!(
                "the sidecar is for {dev}, this is the {} plan",
                plan.name
            ));
        }
    }
    let cap = match &r.capture {
        Some(p) => match Capture::open(p) {
            Ok(cap) => Some(cap),
            Err(e) => {
                c.problems.push(format!("capture unreadable: {e}"));
                None
            }
        },
        None => None,
    };

    let mut mic: BTreeSet<(u16, u16)> = BTreeSet::new();
    if let Some(cap) = &cap {
        if cap.truncated.is_some() {
            c.problems
                .push("capture ends in a damaged block (read up to it)".into());
        }
        for (k, d) in &cap.devices {
            if d.vid == Some(o.vid) {
                mic.insert(*k);
                if !d.interfaces.is_empty() {
                    c.descriptors = true;
                }
                if let Some(b) = d.bcd_device {
                    c.capture_fw = Some(fw_from_bcd(b));
                }
            }
        }
        let is_mic =
            |t: &crate::model::Transfer| mic.is_empty() || mic.contains(&(t.bus, t.device));
        for t in cap.transfers.iter().filter(|t| is_mic(t)) {
            if is_question(t) {
                c.hid_writes += 1;
            }
            if is_write(t) && key_of(t).is_some() {
                c.writes += 1;
            }
            if crate::pairs::is_answer(t) {
                c.answers += 1;
            }
        }
        if let (Some(a), Some(b)) = (&c.capture_fw, &c.fw)
            && a != b
        {
            c.problems.push(format!(
                "firmware in the name is {b}, bcdDevice in the capture reads {a}"
            ));
        }
    }

    if let Some(s) = &side {
        let mut acts: Vec<&crate::analysis::Action> = s.action.iter().collect();
        acts.sort_by(|a, b| a.t.total_cmp(&b.t));
        c.actions = acts.len();
        let off = cap.as_ref().map(|cp| s.offset_for(cp)).unwrap_or(0.0);
        let win = o.window.or(s.window()).unwrap_or(DEFAULT_WINDOW);
        let writes: Vec<f64> = cap
            .as_ref()
            .map(|cp| {
                cp.transfers
                    .iter()
                    .filter(|t| mic.is_empty() || mic.contains(&(t.bus, t.device)))
                    .filter(|t| is_write(t) && key_of(t).is_some())
                    .map(|t| t.t)
                    .collect()
            })
            .unwrap_or_default();
        for (i, a) in acts.iter().enumerate() {
            let start = a.t + off;
            let mut end = start + win;
            if let Some(n) = acts.get(i + 1) {
                end = end.min(n.t + off);
            }
            let had = writes.iter().any(|&t| t >= start && t < end);
            if had {
                c.actions_with_writes += 1;
            }
            logged.push((
                a.what.clone(),
                a.value_text(),
                c.code.clone(),
                had && cap.is_some(),
            ));
        }
    }

    if let Some(spec) = c.code.as_deref().and_then(|code| plan.session(code))
        && cap.is_some()
    {
        let e = spec.expect;
        if e.descriptors && !c.descriptors {
            c.problems
                .push("no descriptors of the microphone (was \"inject descriptors\" on?)".into());
        }
        if e.hid_writes && c.hid_writes == 0 {
            c.problems
                .push("no HID writes, the plan expects some".into());
        }
        if e.writes && c.writes == 0 {
            c.problems
                .push("no host writes, the plan expects some".into());
        }
        if e.answers && c.answers == 0 {
            c.problems.push("no answers from the microphone".into());
        }
        if e.no_hid_writes && c.hid_writes > 0 {
            c.problems.push(format!(
                "{} HID writes, the plan expects none",
                c.hid_writes
            ));
        }
    }
    if c.code.is_none() {
        c.problems
            .push("no session code in the name or sidecar".into());
    }
    if !c.has_capture {
        c.problems.push("no capture file".into());
    }
    c
}

/// Works out the table. Captures are read one at a time.
pub fn coverage(recs: &[Recording], o: &CoverageOpts) -> Report {
    let mut rep = Report::default();
    let plan = match &o.device {
        Some(d) => match podmic::plan(d) {
            Some(p) => p,
            None => {
                let known: Vec<&str> = podmic::PLANS.iter().map(|p| p.device).collect();
                rep.errors.push(format!(
                    "no plan for the device {d} (known: {})",
                    known.join(", ")
                ));
                return rep;
            }
        },
        None => {
            let named: BTreeSet<&str> = recs.iter().filter_map(|r| r.device.as_deref()).collect();
            if named.len() > 1 {
                rep.errors.push(format!(
                    "recordings of more than one microphone ({}); they are never mixed: pick one \
                     with --device",
                    named.iter().copied().collect::<Vec<_>>().join(", ")
                ));
            }
            named
                .first()
                .and_then(|d| podmic::plan(d))
                .unwrap_or(&podmic::PLAN)
        }
    };
    rep.plan = Some(plan);
    // Another microphone's recordings are left out (they are counted in the error above).
    let recs: Vec<&Recording> = recs
        .iter()
        .filter(|r| r.device.as_deref().is_none_or(|d| d == plan.device))
        .collect();
    for r in &recs {
        if let Some(f) = &r.fw {
            rep.firmwares.insert(f.clone());
        }
    }
    if o.fw.is_none() && rep.firmwares.len() > 1 {
        rep.errors.push(format!(
            "recordings from more than one firmware ({}); they are never mixed: pick one with --fw",
            rep.firmwares.iter().cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    let mut logged: Logged = Vec::new();
    for r in recs {
        if let Some(fw) = &o.fw
            && r.fw.as_deref() != Some(fw.as_str())
        {
            continue;
        }
        rep.recordings
            .push(check_recording(r, o, plan, &mut logged));
    }
    let present: BTreeSet<&str> = rep
        .recordings
        .iter()
        .filter_map(|c| c.code.as_deref())
        .collect();
    rep.missing = plan
        .sessions
        .iter()
        .filter(|s| s.required && !present.contains(s.code))
        .map(|s| s.code)
        .collect();

    for setting in plan.settings {
        let mut row = Row {
            setting,
            logged_in: BTreeSet::new(),
            points: BTreeSet::new(),
            logged_values: BTreeSet::new(),
            drag: false,
            not_in_central: false,
            status: "",
        };
        for (what, value, code, had) in &logged {
            if what != setting.key {
                continue;
            }
            if let Some(c) = code {
                row.logged_in.insert(c.clone());
            }
            if value == NOT_IN_CENTRAL {
                row.not_in_central = true;
            } else if is_drag_marker(value) {
                row.drag = true;
            } else {
                row.logged_values.insert(value.clone());
                if *had {
                    row.points.insert(value.clone());
                }
            }
        }
        let need = setting.kind.points_needed();
        row.status = if row.not_in_central && row.points.is_empty() {
            "not in Central"
        } else if row.logged_in.is_empty() {
            "missing"
        } else if matches!(setting.kind, SettingKind::Event | SettingKind::Audio) {
            "logged"
        } else if row.points.len() >= need && (setting.kind != SettingKind::Slider || row.drag) {
            "set"
        } else if row.points.len() >= need {
            "set, no drag"
        } else if row.points.is_empty() {
            "no writes"
        } else {
            "partial"
        };
        rep.rows.push(row);
    }
    for (what, _, _, _) in &logged {
        if plan.setting(what).is_none() && !podmic::EVENT_KEYS.contains(&what.as_str()) {
            rep.unknown_keys.insert(what.clone());
        }
    }
    rep
}

fn yes(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

pub fn format_report(rep: &Report) -> String {
    let plan = rep.plan.unwrap_or(&podmic::PLAN);
    let mut s = String::new();
    for e in &rep.errors {
        s.push_str(&format!("error: {e}\n"));
    }
    s.push_str("Sessions\n");
    s.push_str("  code  descr hid_w  writes  answers  actions  w/writes  recording\n");
    let mut recs: Vec<&RecordingCheck> = rep.recordings.iter().collect();
    let order = |c: &Option<String>| {
        c.as_deref()
            .and_then(|c| plan.sessions.iter().position(|s| s.code == c))
            .unwrap_or(usize::MAX)
    };
    recs.sort_by(|a, b| {
        order(&a.code)
            .cmp(&order(&b.code))
            .then(a.stem.cmp(&b.stem))
    });
    for c in recs {
        s.push_str(&format!(
            "  {:<5} {:<4}  {:>5}  {:>6}  {:>7}  {:>7}  {:>8}  {}\n",
            c.code.as_deref().unwrap_or("?"),
            if c.has_capture {
                yes(c.descriptors)
            } else {
                "-"
            },
            c.hid_writes,
            c.writes,
            c.answers,
            c.actions,
            c.actions_with_writes,
            c.stem
        ));
        for p in &c.problems {
            s.push_str(&format!("        ! {p}\n"));
        }
    }

    s.push_str(&format!("\nCoverage of the {} ({})\n", plan.name, plan.doc));
    s.push_str(&format!(
        "  {:<30} {:<18} {:<7} {:<10} {:>6}  {:<4}  status\n",
        "setting", "key", "kind", "logged in", "points", "drag"
    ));
    for r in &rep.rows {
        let need = r.setting.kind.points_needed();
        s.push_str(&format!(
            "  {:<30} {:<18} {:<7} {:<10} {:>6}  {:<4}  {}\n",
            r.setting.name,
            r.setting.key,
            r.setting.kind.name(),
            if r.logged_in.is_empty() {
                "-".to_string()
            } else {
                r.logged_in.iter().cloned().collect::<Vec<_>>().join(",")
            },
            format!("{}/{}", r.points.len(), need),
            if r.setting.kind == SettingKind::Slider {
                yes(r.drag)
            } else {
                "-"
            },
            r.status
        ));
    }

    let present: BTreeSet<&str> = rep
        .recordings
        .iter()
        .filter_map(|c| c.code.as_deref())
        .collect();
    let have = |c: &[&str]| c.iter().all(|x| present.contains(x));
    let state = |c: &[&str]| if have(c) { "present" } else { "missing" };
    s.push_str(&format!(
        "\nRead back (Lest) needs {}: {}. Remembered (Husket) needs {}: {}.\n",
        plan.read_back.join(", "),
        state(plan.read_back),
        plan.memory.join(", "),
        state(plan.memory)
    ));
    s.push_str("Both are decided in the analysis (chapter 7), not here.\n");

    s.push_str("\nGaps\n");
    let mut gaps = 0;
    let lin: Vec<&str> = rep
        .missing
        .iter()
        .copied()
        .filter(|c| c.starts_with('L'))
        .collect();
    let win: Vec<&str> = rep
        .missing
        .iter()
        .copied()
        .filter(|c| c.starts_with('W'))
        .collect();
    if !win.is_empty() {
        gaps += 1;
        s.push_str(&format!("  Windows sessions missing: {}\n", win.join(", ")));
    }
    if !lin.is_empty() {
        gaps += 1;
        s.push_str(&format!("  Linux sessions missing: {}\n", lin.join(", ")));
    }
    for r in &rep.rows {
        if !matches!(r.status, "set" | "logged" | "not in Central") {
            gaps += 1;
            if matches!(r.setting.kind, SettingKind::Event | SettingKind::Audio) {
                s.push_str(&format!(
                    "  {} ({}): not logged\n",
                    r.setting.key,
                    r.setting.sessions.join(", ")
                ));
                continue;
            }
            s.push_str(&format!(
                "  {} ({}): {} ({}/{} points with writes{})\n",
                r.setting.key,
                r.setting.sessions.join(", "),
                r.status,
                r.points.len(),
                r.setting.kind.points_needed(),
                if r.setting.kind == SettingKind::Slider && !r.drag {
                    ", no drag"
                } else {
                    ""
                }
            ));
        }
    }
    for c in &rep.recordings {
        if !c.problems.is_empty() {
            gaps += 1;
            s.push_str(&format!(
                "  {} ({}): {}\n",
                c.code.as_deref().unwrap_or("?"),
                c.stem,
                c.problems.join("; ")
            ));
        }
    }
    if !rep.unknown_keys.is_empty() {
        s.push_str(&format!(
            "  note: keys that are not in the plan: {}\n",
            rep.unknown_keys
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if gaps == 0 {
        s.push_str("  none\n");
    }
    s
}
