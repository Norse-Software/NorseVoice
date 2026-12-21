//! `values`: every distinct value per register, in the order they first appeared.
//!
//! A slow drag of a slider gives hundreds of writes between two logged points. This lists each
//! distinct payload once per register, with when it was first and last seen, how often, which
//! byte positions differ from the previous distinct value, and (with a sidecar) the last logged
//! action before it.

use std::collections::{BTreeSet, HashMap};

use crate::analysis::{Action, is_write, key_of};
use crate::model::{Dir, Kind, Transfer, csv_field, hex, hex_short};

#[derive(Clone, Debug, Default)]
pub struct ValueOpts {
    pub device: Option<u16>,
    /// The first `prefix` payload bytes are part of the register (for protocols that put a
    /// command byte inside one report, such as `09 3e ...` on the Wireless Micro).
    pub prefix: usize,
    /// Also list what the device sends (interrupt IN, class reads), not only host writes.
    pub answers: bool,
    pub from: Option<f64>,
    pub to: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Value {
    /// 1-based position among the distinct values of the register.
    pub n: usize,
    pub first_t: f64,
    pub last_t: f64,
    pub count: usize,
    pub data: Vec<u8>,
    /// Byte offsets that differ from the previous distinct value (empty for the first).
    pub changed: Vec<usize>,
    /// The last action logged at or before `first_t` (what, value).
    pub action: Option<(String, String)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Register {
    pub key: String,
    /// Number of transfers (writes or reads) to the register.
    pub total: usize,
    pub values: Vec<Value>,
}

impl Register {
    /// Byte offsets that are not the same in all distinct values.
    pub fn varying(&self) -> Vec<usize> {
        let mut s = BTreeSet::new();
        for v in &self.values {
            s.extend(v.changed.iter().copied());
        }
        s.into_iter().collect()
    }
}

fn wanted(t: &Transfer, o: &ValueOpts) -> bool {
    if o.device.is_some_and(|d| t.device != d)
        || o.from.is_some_and(|f| t.t < f)
        || o.to.is_some_and(|x| t.t > x)
    {
        return false;
    }
    if is_write(t) {
        return true;
    }
    o.answers && t.dir == Dir::In && matches!(t.kind, Kind::Interrupt | Kind::Control | Kind::Bulk)
}

/// Collects the registers in the order they were first used.
///
/// `actions` are sidecar actions with times already on the capture clock (offset applied).
pub fn values(transfers: &[Transfer], o: &ValueOpts, actions: &[Action]) -> Vec<Register> {
    let mut acts: Vec<&Action> = actions.iter().collect();
    acts.sort_by(|a, b| a.t.total_cmp(&b.t));
    let action_at = |t: f64| -> Option<(String, String)> {
        acts.iter()
            .rev()
            .find(|a| a.t <= t)
            .map(|a| (a.what.clone(), a.value_text()))
    };

    let mut regs: Vec<Register> = Vec::new();
    let mut by_key: HashMap<String, (usize, HashMap<Vec<u8>, usize>)> = HashMap::new();
    for t in transfers.iter().filter(|t| wanted(t, o)) {
        let Some(mut key) = key_of(t) else { continue };
        if o.prefix > 0 {
            let p = &t.data[..o.prefix.min(t.data.len())];
            key.push_str(&format!(" [{}]", hex(p)));
        }
        let (ri, seen) = by_key.entry(key.clone()).or_insert_with(|| {
            regs.push(Register {
                key,
                total: 0,
                values: Vec::new(),
            });
            (regs.len() - 1, HashMap::new())
        });
        let reg = &mut regs[*ri];
        reg.total += 1;
        match seen.get(&t.data) {
            Some(&vi) => {
                let v = &mut reg.values[vi];
                v.count += 1;
                v.last_t = t.t;
            }
            None => {
                let changed = match reg.values.last() {
                    None => Vec::new(),
                    Some(prev) => {
                        let n = prev.data.len().max(t.data.len());
                        (0..n)
                            .filter(|&i| prev.data.get(i) != t.data.get(i))
                            .collect()
                    }
                };
                seen.insert(t.data.clone(), reg.values.len());
                reg.values.push(Value {
                    n: reg.values.len() + 1,
                    first_t: t.t,
                    last_t: t.t,
                    count: 1,
                    data: t.data.clone(),
                    changed,
                    action: action_at(t.t),
                });
            }
        }
    }
    regs
}

fn offsets(o: &[usize]) -> String {
    o.iter()
        .map(|x| x.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn format_values(regs: &[Register]) -> String {
    let mut s = String::new();
    for r in regs {
        let var = r.varying();
        s.push_str(&format!(
            "{}\n    {} distinct values in {} transfers; bytes that vary: {}\n",
            r.key,
            r.values.len(),
            r.total,
            if var.is_empty() {
                "none".to_string()
            } else {
                offsets(&var)
            }
        ));
        s.push_str("       #   first_t    last_t  count  action                     payload\n");
        for v in &r.values {
            let act = v
                .action
                .as_ref()
                .map(|(w, x)| {
                    if x.is_empty() {
                        w.clone()
                    } else {
                        format!("{w}={x}")
                    }
                })
                .unwrap_or_else(|| "-".into());
            s.push_str(&format!(
                "    {:>4} {:>9.4} {:>9.4} {:>6}  {:<25}  [{}]{}\n",
                v.n,
                v.first_t,
                v.last_t,
                v.count,
                act,
                hex_short(&v.data),
                if v.changed.is_empty() {
                    String::new()
                } else {
                    format!("  changed {}", offsets(&v.changed))
                }
            ));
        }
    }
    s
}

/// One line per distinct value, with a header line.
pub fn values_csv(regs: &[Register]) -> String {
    let mut s =
        String::from("register,n,first_t,last_t,count,payload_hex,changed,action,action_value\n");
    for r in regs {
        for v in &r.values {
            let (w, x) = v.action.clone().unwrap_or_default();
            let cols = [
                r.key.clone(),
                v.n.to_string(),
                format!("{:.6}", v.first_t),
                format!("{:.6}", v.last_t),
                v.count.to_string(),
                hex(&v.data),
                offsets(&v.changed),
                w,
                x,
            ];
            let line: Vec<String> = cols.iter().map(|c| csv_field(c)).collect();
            s.push_str(&line.join(","));
            s.push('\n');
        }
    }
    s
}
