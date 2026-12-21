//! `pairs`: questions from the host and the device's answers side by side.
//!
//! A *question* is a HID write from the host: `SET_REPORT` on the control endpoint or an
//! interrupt OUT transfer. An *answer* is an interrupt IN transfer with data from the same device.
//! Answers are matched first in, first out: the oldest open question that is not older than
//! `timeout` gets the next answer. A question that waits longer than `timeout` is closed as
//! "no answer". An answer with no open question is "unsolicited" (a wheel press, a status the
//! device sends on its own, or an answer that came too late; it is then marked "late?").
//!
//! Class requests that read (`GET_REPORT`, UAC `GET_CUR` and friends) carry their answer in the
//! same control transfer and are listed with status "control".

use std::collections::{BTreeMap, VecDeque};

use crate::model::{Dir, Kind, ReqType, Transfer, csv_field, hex, hex_short};

/// Options for [`pairs`].
#[derive(Clone, Debug)]
pub struct PairOpts {
    pub device: Option<u16>,
    /// Seconds a question waits for its answer.
    pub timeout: f64,
    pub from: Option<f64>,
    pub to: Option<f64>,
    /// Byte offset that should be the same in question and answer (the command byte in the
    /// Wireless Micro protocol). `None` turns the check off.
    pub echo_byte: Option<usize>,
}

impl Default for PairOpts {
    fn default() -> Self {
        PairOpts {
            device: None,
            timeout: 0.25,
            from: None,
            to: None,
            echo_byte: Some(1),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairStatus {
    /// Answered within the timeout, and the echo byte (if checked) is the same.
    Ok,
    /// Answered within the timeout, but the echo byte differs: maybe the answer to another
    /// question (H10 in the PodMic plan).
    EchoDiffers,
    NoAnswer,
    /// An answer with no open question.
    Unsolicited,
    /// An answer with no open question shortly after a question timed out.
    Late,
    /// A class read: the answer is the data stage of the same control transfer.
    Control,
}

impl PairStatus {
    pub fn name(self) -> &'static str {
        match self {
            PairStatus::Ok => "ok",
            PairStatus::EchoDiffers => "echo differs",
            PairStatus::NoAnswer => "no answer",
            PairStatus::Unsolicited => "unsolicited",
            PairStatus::Late => "late?",
            PairStatus::Control => "control",
        }
    }
}

/// One side of a pair.
#[derive(Clone, Debug, PartialEq)]
pub struct Side {
    pub t: f64,
    /// Short label: `SET_REPORT id=0x09`, `ep0x02 OUT`, `ep0x81 IN`, `GET_CUR wValue=...`.
    pub label: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    pub bus: u16,
    pub device: u16,
    pub question: Option<Side>,
    pub answer: Option<Side>,
    pub status: PairStatus,
}

impl Pair {
    /// Time of the row: the question, or the answer when there is none.
    pub fn t(&self) -> f64 {
        self.question
            .as_ref()
            .or(self.answer.as_ref())
            .map(|s| s.t)
            .unwrap_or(0.0)
    }

    /// Answer time minus question time, in seconds.
    pub fn latency(&self) -> Option<f64> {
        match (&self.question, &self.answer) {
            (Some(q), Some(a)) if self.status != PairStatus::Control => Some(a.t - q.t),
            _ => None,
        }
    }
}

/// A HID write from the host.
pub fn is_question(t: &Transfer) -> bool {
    if t.dir != Dir::Out || !t.is_hid() {
        return false;
    }
    match t.kind {
        Kind::Interrupt => true,
        Kind::Control => t.setup.is_some_and(|s| s.b_request == 9),
        _ => false,
    }
}

/// Interrupt IN with data.
pub fn is_answer(t: &Transfer) -> bool {
    t.kind == Kind::Interrupt && t.dir == Dir::In && !t.data.is_empty()
}

/// A class read whose answer is its own data stage.
fn is_class_read(t: &Transfer) -> bool {
    t.kind == Kind::Control
        && t.dir == Dir::In
        && t.setup.is_some_and(|s| s.req_type() == ReqType::Class)
}

fn label(t: &Transfer) -> String {
    match (t.kind, t.setup) {
        (Kind::Control, Some(s)) if t.is_hid() && matches!(s.b_request, 1 | 9) => format!(
            "{} id={:#04x}",
            t.req_name().unwrap_or_default(),
            s.w_value & 0xff
        ),
        (Kind::Control, Some(s)) => format!(
            "{} wValue={:#06x} wIndex={:#06x}",
            t.req_name().unwrap_or_default(),
            s.w_value,
            s.w_index
        ),
        _ => format!(
            "ep{:#04x} {}",
            t.ep,
            if t.dir == Dir::In { "IN" } else { "OUT" }
        ),
    }
}

fn side(t: &Transfer) -> Side {
    Side {
        t: t.t,
        label: label(t),
        data: t.data.clone(),
    }
}

/// Pairs questions and answers; see the module documentation.
pub fn pairs(transfers: &[Transfer], o: &PairOpts) -> Vec<Pair> {
    // Per device: open questions (oldest first) and the time the last question timed out.
    struct Dev {
        open: VecDeque<usize>,
        last_expired: Option<f64>,
    }
    let mut devs: BTreeMap<(u16, u16), Dev> = BTreeMap::new();
    let mut out: Vec<Pair> = Vec::new();
    let in_range = |t: &Transfer| {
        o.device.is_none_or(|d| t.device == d)
            && o.from.is_none_or(|f| t.t >= f)
            && o.to.is_none_or(|x| t.t <= x)
    };

    // Closes questions that waited longer than the timeout at time `now`.
    fn expire(dev: &mut Dev, out: &mut [Pair], now: f64, timeout: f64) {
        while let Some(&i) = dev.open.front() {
            let qt = out[i].question.as_ref().map(|q| q.t).unwrap_or(now);
            if now - qt > timeout {
                dev.open.pop_front();
                dev.last_expired = Some(qt + timeout);
            } else {
                break;
            }
        }
    }

    for t in transfers.iter().filter(|t| in_range(t)) {
        let key = (t.bus, t.device);
        if is_class_read(t) {
            out.push(Pair {
                bus: t.bus,
                device: t.device,
                question: Some(Side {
                    t: t.t,
                    label: label(t),
                    data: Vec::new(),
                }),
                answer: Some(side(t)),
                status: PairStatus::Control,
            });
            continue;
        }
        let question = is_question(t);
        let answer = is_answer(t);
        if !question && !answer {
            continue;
        }
        let dev = devs.entry(key).or_insert(Dev {
            open: VecDeque::new(),
            last_expired: None,
        });
        expire(dev, &mut out, t.t, o.timeout);
        if question {
            dev.open.push_back(out.len());
            out.push(Pair {
                bus: t.bus,
                device: t.device,
                question: Some(side(t)),
                answer: None,
                status: PairStatus::NoAnswer,
            });
            continue;
        }
        match dev.open.pop_front() {
            Some(i) => {
                let a = side(t);
                let echo_ok = match (o.echo_byte, out[i].question.as_ref()) {
                    (Some(b), Some(q)) => match (q.data.get(b), a.data.get(b)) {
                        (Some(x), Some(y)) => x == y,
                        _ => true,
                    },
                    _ => true,
                };
                out[i].status = if echo_ok {
                    PairStatus::Ok
                } else {
                    PairStatus::EchoDiffers
                };
                out[i].answer = Some(a);
            }
            None => {
                let late = dev
                    .last_expired
                    .is_some_and(|e| t.t - e <= 4.0 * o.timeout.max(0.25));
                out.push(Pair {
                    bus: t.bus,
                    device: t.device,
                    question: None,
                    answer: Some(side(t)),
                    status: if late {
                        PairStatus::Late
                    } else {
                        PairStatus::Unsolicited
                    },
                });
            }
        }
    }
    out.sort_by(|a, b| a.t().total_cmp(&b.t()));
    out
}

fn side_text(s: &Option<Side>) -> String {
    match s {
        Some(s) if s.data.is_empty() => s.label.clone(),
        Some(s) => format!("{} [{}]", s.label, hex_short(&s.data)),
        None => "-".into(),
    }
}

/// One line per pair.
pub fn format_pairs(rows: &[Pair]) -> String {
    let mut s = String::from("        t  dev     ms  status        question  =>  answer\n");
    for p in rows {
        let ms = p
            .latency()
            .map(|l| format!("{:6.1}", l * 1000.0))
            .unwrap_or_else(|| "     -".into());
        s.push_str(&format!(
            "{:>9.4}  {}.{:<3} {}  {:<12}  {}  =>  {}\n",
            p.t(),
            p.bus,
            p.device,
            ms,
            p.status.name(),
            side_text(&p.question),
            side_text(&p.answer)
        ));
    }
    s
}

/// CSV with a header line.
pub fn pairs_csv(rows: &[Pair]) -> String {
    let mut s = String::from(
        "t,device,status,latency_ms,question_t,question,question_hex,answer_t,answer,answer_hex\n",
    );
    for p in rows {
        let q = p.question.as_ref();
        let a = p.answer.as_ref();
        let cols = [
            format!("{:.6}", p.t()),
            format!("{}.{}", p.bus, p.device),
            p.status.name().to_string(),
            p.latency()
                .map(|l| format!("{:.3}", l * 1000.0))
                .unwrap_or_default(),
            q.map(|x| format!("{:.6}", x.t)).unwrap_or_default(),
            q.map(|x| x.label.clone()).unwrap_or_default(),
            q.map(|x| hex(&x.data)).unwrap_or_default(),
            a.map(|x| format!("{:.6}", x.t)).unwrap_or_default(),
            a.map(|x| x.label.clone()).unwrap_or_default(),
            a.map(|x| hex(&x.data)).unwrap_or_default(),
        ];
        let line: Vec<String> = cols.iter().map(|c| csv_field(c)).collect();
        s.push_str(&line.join(","));
        s.push('\n');
    }
    s
}

/// Identical questions grouped: how often, how many were answered, which answers came, and how
/// long they took.
#[derive(Clone, Debug, PartialEq)]
pub struct PairGroup {
    pub question: String,
    pub count: usize,
    pub answered: usize,
    pub echo_differs: usize,
    /// Distinct answers with how often each came, most frequent first.
    pub answers: Vec<(String, usize)>,
    /// (min, median, max) latency in seconds.
    pub latency: Option<(f64, f64, f64)>,
}

/// Per question while grouping: count, answered, echo differs, answers, latencies.
type GroupAcc = (usize, usize, usize, BTreeMap<String, usize>, Vec<f64>);

pub fn group(rows: &[Pair]) -> Vec<PairGroup> {
    let mut m: BTreeMap<String, GroupAcc> = BTreeMap::new();
    for p in rows {
        let q = match (&p.question, p.status) {
            (Some(_), PairStatus::Control) => format!("{} (control read)", side_text(&p.question)),
            (Some(_), _) => side_text(&p.question),
            (None, st) => format!("({})", st.name()),
        };
        let e = m.entry(q).or_default();
        e.0 += 1;
        if let Some(a) = &p.answer {
            if p.question.is_some() {
                e.1 += 1;
            }
            *e.3.entry(hex_short(&a.data)).or_default() += 1;
        }
        if p.status == PairStatus::EchoDiffers {
            e.2 += 1;
        }
        if let Some(l) = p.latency() {
            e.4.push(l);
        }
    }
    let mut out: Vec<PairGroup> = m
        .into_iter()
        .map(
            |(question, (count, answered, echo_differs, ans, mut lat))| {
                lat.sort_by(f64::total_cmp);
                let latency =
                    (!lat.is_empty()).then(|| (lat[0], lat[lat.len() / 2], lat[lat.len() - 1]));
                let mut answers: Vec<(String, usize)> = ans.into_iter().collect();
                answers.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                PairGroup {
                    question,
                    count,
                    answered,
                    echo_differs,
                    answers,
                    latency,
                }
            },
        )
        .collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then(a.question.cmp(&b.question)));
    out
}

pub fn format_groups(groups: &[PairGroup], max_answers: usize) -> String {
    let mut s = String::new();
    for g in groups {
        let lat = g
            .latency
            .map(|(a, m, b)| {
                format!(
                    "  ms min/median/max {:.1}/{:.1}/{:.1}",
                    a * 1000.0,
                    m * 1000.0,
                    b * 1000.0
                )
            })
            .unwrap_or_default();
        let echo = if g.echo_differs > 0 {
            format!("  echo differs {}", g.echo_differs)
        } else {
            String::new()
        };
        s.push_str(&format!(
            "{}\n    {}x, answered {}{}{}\n",
            g.question, g.count, g.answered, echo, lat
        ));
        for (a, n) in g.answers.iter().take(max_answers) {
            s.push_str(&format!("      {n:>5}x  [{a}]\n"));
        }
        if g.answers.len() > max_answers {
            s.push_str(&format!(
                "      ... {} more distinct answers\n",
                g.answers.len() - max_answers
            ));
        }
    }
    s
}
