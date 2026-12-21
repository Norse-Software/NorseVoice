//! Validation: a [`StudioConfig`] is checked in full before anything is rendered, and every
//! problem is reported at once, in plain English.

use crate::model::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// One problem in a studio.
#[derive(Clone, Debug, PartialEq)]
pub enum StudioError {
    /// The schema version is not one this code knows.
    Schema(u32),
    /// The sample rate is not 44100, 48000 or 96000.
    Rate(u32),
    /// The quantum is not a power of two from 32 to 2048.
    Quantum(u32),
    /// No channels or no buses.
    Empty(&'static str),
    /// An id breaks the id rules.
    BadId {
        /// The id.
        id: String,
        /// Why.
        why: &'static str,
    },
    /// Two channels or buses share an id.
    DuplicateId(String),
    /// A shown name breaks the name rules.
    BadName {
        /// Whose name.
        id: String,
        /// Why.
        why: &'static str,
    },
    /// Two channels or buses share a shown name.
    DuplicateName(String),
    /// A device target is not a plausible PipeWire node name.
    BadTarget {
        /// The channel or bus.
        id: String,
        /// The target.
        target: String,
    },
    /// A send names something that does not exist.
    UnknownSource {
        /// The bus.
        bus: String,
        /// The missing source.
        from: String,
    },
    /// A bus has two sends from the same source.
    DuplicateSend {
        /// The bus.
        bus: String,
        /// The source.
        from: String,
    },
    /// A channel is fed by a bus that does not exist.
    UnknownBus {
        /// The channel.
        channel: String,
        /// The missing bus.
        bus: String,
    },
    /// The routing feeds back into itself.
    Loop(Vec<String>),
    /// A mix-minus names a channel or bus that does not exist or is the wrong kind.
    MixMinusTarget {
        /// The mix-minus bus.
        bus: String,
        /// Why.
        why: String,
    },
    /// A mix-minus bus would let the excluded channel hear itself.
    MixMinusHearsExcluded {
        /// The mix-minus bus.
        bus: String,
        /// The excluded channel.
        channel: String,
    },
    /// A mix-minus bus is not exactly the bus it follows minus the excluded channel.
    MixMinusMismatch {
        /// The mix-minus bus.
        bus: String,
        /// The bus it follows.
        follows: String,
        /// Channels the followed bus has and this one lacks.
        missing: Vec<String>,
        /// Channels this one has and the followed bus lacks.
        extra: Vec<String>,
    },
    /// Effects on a channel that may not have them.
    EffectsNotAllowed {
        /// The channel.
        channel: String,
        /// Why.
        why: &'static str,
    },
    /// An effect setting is out of range.
    EffectRange {
        /// The channel.
        channel: String,
        /// Effect number (from 1).
        effect: usize,
        /// Why.
        why: &'static str,
    },
    /// A gain is not a number in the allowed range.
    GainRange {
        /// Where.
        what: String,
        /// The gain.
        db: f32,
    },
}

impl fmt::Display for StudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use StudioError::*;
        match self {
            Schema(v) => write!(
                f,
                "studio schema {v} is not known; this version reads schema {SCHEMA}"
            ),
            Rate(r) => write!(
                f,
                "sample rate {r} Hz is not supported; use 44100, 48000 or 96000"
            ),
            Quantum(q) => write!(
                f,
                "quantum {q} is not a power of two from 32 to 2048; 256 is a good start"
            ),
            Empty(what) => write!(f, "the studio has no {what}; add at least one"),
            BadId { id, why } => write!(f, "id \"{id}\" {why}"),
            DuplicateId(id) => write!(f, "id \"{id}\" is used twice; channels and buses share ids"),
            BadName { id, why } => write!(f, "the name of \"{id}\" {why}"),
            DuplicateName(n) => write!(f, "the name \"{n}\" is used twice"),
            BadTarget { id, target } => write!(
                f,
                "\"{id}\" targets \"{target}\", which is not a PipeWire node name of another program \
                 (letters, digits and . _ - : only, and not one of ours)"
            ),
            UnknownSource { bus, from } => {
                write!(
                    f,
                    "bus \"{bus}\" has a send from \"{from}\", which does not exist"
                )
            }
            DuplicateSend { bus, from } => {
                write!(f, "bus \"{bus}\" has two sends from \"{from}\"; keep one")
            }
            UnknownBus { channel, bus } => write!(
                f,
                "channel \"{channel}\" is fed by bus \"{bus}\", which does not exist"
            ),
            Loop(path) => write!(
                f,
                "the routing loops ({}); sound would feed back into itself",
                path.join(" -> ")
            ),
            MixMinusTarget { bus, why } => write!(f, "mix-minus bus \"{bus}\": {why}"),
            MixMinusHearsExcluded { bus, channel } => write!(
                f,
                "mix-minus bus \"{bus}\" carries \"{channel}\", so callers would hear themselves"
            ),
            MixMinusMismatch {
                bus,
                follows,
                missing,
                extra,
            } => {
                write!(
                    f,
                    "mix-minus bus \"{bus}\" is not \"{follows}\" minus one channel"
                )?;
                if !missing.is_empty() {
                    write!(f, "; it lacks {}", missing.join(", "))?;
                }
                if !extra.is_empty() {
                    write!(f, "; it also has {}", extra.join(", "))?;
                }
                Ok(())
            }
            EffectsNotAllowed { channel, why } => {
                write!(f, "channel \"{channel}\" cannot have effects: {why}")
            }
            EffectRange {
                channel,
                effect,
                why,
            } => write!(f, "channel \"{channel}\", effect {effect}: {why}"),
            GainRange { what, db } => write!(
                f,
                "{what}: gain {db} dB is outside {MIN_GAIN_DB} to +{MAX_GAIN_DB} dB"
            ),
        }
    }
}

impl std::error::Error for StudioError {}

/// Checks the whole studio. Returns every problem found, or `Ok` when it may be rendered.
pub fn validate(s: &StudioConfig) -> Result<(), Vec<StudioError>> {
    let mut errs = Vec::new();
    if s.schema != SCHEMA {
        errs.push(StudioError::Schema(s.schema));
    }
    if ![44_100, 48_000, 96_000].contains(&s.rate) {
        errs.push(StudioError::Rate(s.rate));
    }
    if !s.quantum.is_power_of_two() || !(32..=2048).contains(&s.quantum) {
        errs.push(StudioError::Quantum(s.quantum));
    }
    if s.channels.is_empty() {
        errs.push(StudioError::Empty("channels"));
    }
    if s.buses.is_empty() {
        errs.push(StudioError::Empty("buses"));
    }

    // Ids and names.
    let mut ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    let all = s
        .channels
        .iter()
        .map(|c| (&c.id, &c.name))
        .chain(s.buses.iter().map(|b| (&b.id, &b.name)));
    for (id, name) in all {
        if let Some(why) = id_problem(id) {
            errs.push(StudioError::BadId {
                id: id.clone(),
                why,
            });
        }
        if !ids.insert(id.as_str()) {
            errs.push(StudioError::DuplicateId(id.clone()));
        }
        if let Some(why) = name_problem(name) {
            errs.push(StudioError::BadName {
                id: id.clone(),
                why,
            });
        }
        if !names.insert(name.to_lowercase()) {
            errs.push(StudioError::DuplicateName(name.clone()));
        }
    }

    // Channels.
    for c in &s.channels {
        check_gain(&mut errs, format!("channel \"{}\"", c.id), c.gain_db);
        match &c.source {
            ChannelSource::Device { target, .. } => check_target(&mut errs, &c.id, target),
            ChannelSource::AppSink => {}
            ChannelSource::Bus { bus } => {
                if s.bus(bus).is_none() {
                    errs.push(StudioError::UnknownBus {
                        channel: c.id.clone(),
                        bus: bus.clone(),
                    });
                }
            }
        }
        check_effects(&mut errs, c);
    }

    // Buses.
    for b in &s.buses {
        if let BusOutput::Device { target } = &b.output {
            check_target(&mut errs, &b.id, target);
        }
        let mut seen = BTreeSet::new();
        for send in &b.inputs {
            check_gain(
                &mut errs,
                format!("send \"{}\" -> \"{}\"", send.from, b.id),
                send.gain_db,
            );
            if !ids.contains(send.from.as_str()) {
                errs.push(StudioError::UnknownSource {
                    bus: b.id.clone(),
                    from: send.from.clone(),
                });
            }
            if !seen.insert(send.from.as_str()) {
                errs.push(StudioError::DuplicateSend {
                    bus: b.id.clone(),
                    from: send.from.clone(),
                });
            }
        }
    }

    // Loops (also a send from the bus itself), then mix-minus, which needs a loop-free graph.
    if errs.is_empty() {
        if let Some(path) = find_loop(s) {
            errs.push(StudioError::Loop(path));
        } else {
            check_mix_minus(&mut errs, s);
        }
    }

    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

fn id_problem(id: &str) -> Option<&'static str> {
    let mut chars = id.chars();
    match chars.next() {
        None => return Some("is empty"),
        Some(c) if !c.is_ascii_lowercase() => return Some("must start with a letter a-z"),
        _ => {}
    }
    if id.len() > MAX_ID {
        return Some("is too long (at most 24 characters)");
    }
    if !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
        return Some("may only have a-z, 0-9 and _");
    }
    None
}

fn name_problem(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() {
        return Some("is empty");
    }
    if name.trim() != name {
        return Some("starts or ends with a space");
    }
    if name.chars().count() > MAX_NAME {
        return Some("is too long (at most 40 characters)");
    }
    if name.chars().any(|c| c.is_control()) {
        return Some("has a control character");
    }
    None
}

fn check_target(errs: &mut Vec<StudioError>, id: &str, target: &Option<String>) {
    let Some(t) = target else { return };
    let ok = !t.is_empty()
        && t.len() <= 200
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'))
        && !t.starts_with(crate::NODE_PREFIX);
    if !ok {
        errs.push(StudioError::BadTarget {
            id: id.into(),
            target: t.clone(),
        });
    }
}

fn check_gain(errs: &mut Vec<StudioError>, what: String, db: f32) {
    if !db.is_finite() || !(MIN_GAIN_DB..=MAX_GAIN_DB).contains(&db) {
        errs.push(StudioError::GainRange { what, db });
    }
}

fn check_effects(errs: &mut Vec<StudioError>, c: &Channel) {
    if c.effects.is_empty() {
        return;
    }
    let not_allowed = |why| StudioError::EffectsNotAllowed {
        channel: c.id.clone(),
        why,
    };
    if c.kind != ChannelKind::Mic {
        errs.push(not_allowed("effects are only for microphone channels"));
        return;
    }
    match &c.source {
        ChannelSource::Device { has_dsp: true, .. } => {
            errs.push(not_allowed(
                "the microphone has its own DSP; use its settings instead",
            ));
            return;
        }
        ChannelSource::Device { .. } => {}
        _ => {
            errs.push(not_allowed("the channel is not fed by a microphone"));
            return;
        }
    }
    if c.effects.len() > 8 {
        errs.push(not_allowed("at most 8 effects"));
    }
    for (i, e) in c.effects.iter().enumerate() {
        let (freq, q, gain) = match *e {
            Effect::HighPass { freq } => (freq, 0.707, 0.0),
            Effect::LowShelf { freq, gain_db } | Effect::HighShelf { freq, gain_db } => {
                (freq, 0.707, gain_db)
            }
            Effect::Peaking { freq, q, gain_db } => (freq, q, gain_db),
        };
        let why = if !freq.is_finite() || !(20.0..=20_000.0).contains(&freq) {
            Some("frequency must be 20 to 20000 Hz")
        } else if !q.is_finite() || !(0.1..=10.0).contains(&q) {
            Some("Q must be 0.1 to 10")
        } else if !gain.is_finite() || !(-18.0..=18.0).contains(&gain) {
            Some("gain must be -18 to +18 dB")
        } else {
            None
        };
        if let Some(why) = why {
            errs.push(StudioError::EffectRange {
                channel: c.id.clone(),
                effect: i + 1,
                why,
            });
        }
    }
}

/// What each node feeds from: a bus from its sends, a channel from its bus (if any).
fn upstream(s: &StudioConfig) -> BTreeMap<&str, Vec<&str>> {
    let mut g: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for c in &s.channels {
        let deps = match &c.source {
            ChannelSource::Bus { bus } => vec![bus.as_str()],
            _ => Vec::new(),
        };
        g.insert(&c.id, deps);
    }
    for b in &s.buses {
        g.insert(&b.id, b.inputs.iter().map(|i| i.from.as_str()).collect());
    }
    g
}

/// A loop in the routing, as the path that closes it (`a -> b -> a`), or `None`.
pub fn find_loop(s: &StudioConfig) -> Option<Vec<String>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Visiting,
        Done,
    }
    fn visit<'a>(
        n: &'a str,
        g: &BTreeMap<&'a str, Vec<&'a str>>,
        marks: &mut BTreeMap<&'a str, Mark>,
        stack: &mut Vec<&'a str>,
    ) -> Option<Vec<String>> {
        match marks.get(n) {
            Some(Mark::Done) => return None,
            Some(Mark::Visiting) => {
                let start = stack.iter().position(|x| *x == n).unwrap_or(0);
                let mut path: Vec<String> = stack[start..].iter().map(|x| x.to_string()).collect();
                path.push(n.to_string());
                return Some(path);
            }
            None => {}
        }
        marks.insert(n, Mark::Visiting);
        stack.push(n);
        for dep in g.get(n).into_iter().flatten() {
            if let Some(p) = visit(dep, g, marks, stack) {
                return Some(p);
            }
        }
        stack.pop();
        marks.insert(n, Mark::Done);
        None
    }
    let g = upstream(s);
    let mut marks = BTreeMap::new();
    for n in g.keys() {
        let mut stack = Vec::new();
        if let Some(p) = visit(n, &g, &mut marks, &mut stack) {
            return Some(p);
        }
    }
    None
}

/// Every channel heard on a node (channel or bus), following buses and bus-fed channels. Call only
/// on a loop-free studio ([`find_loop`] is `None`).
pub fn heard(s: &StudioConfig, id: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut todo = vec![id.to_string()];
    let mut seen = BTreeSet::new();
    while let Some(n) = todo.pop() {
        if !seen.insert(n.clone()) {
            continue;
        }
        if let Some(c) = s.channel(&n) {
            out.insert(c.id.clone());
            if let ChannelSource::Bus { bus } = &c.source {
                todo.push(bus.clone());
            }
        } else if let Some(b) = s.bus(&n) {
            todo.extend(b.inputs.iter().map(|i| i.from.clone()));
        }
    }
    out
}

fn check_mix_minus(errs: &mut Vec<StudioError>, s: &StudioConfig) {
    for b in &s.buses {
        let BusRole::MixMinus { excludes, follows } = &b.role else {
            continue;
        };
        let target = |why: String| StudioError::MixMinusTarget {
            bus: b.id.clone(),
            why,
        };
        if s.channel(excludes).is_none() {
            errs.push(target(format!("\"{excludes}\" is not a channel")));
            continue;
        }
        if follows == &b.id {
            errs.push(target("it cannot follow itself".into()));
            continue;
        }
        if s.bus(follows).is_none() {
            errs.push(target(format!("\"{follows}\" is not a bus")));
            continue;
        }
        let mine = heard(s, &b.id);
        if mine.contains(excludes) {
            errs.push(StudioError::MixMinusHearsExcluded {
                bus: b.id.clone(),
                channel: excludes.clone(),
            });
            continue;
        }
        let mut want = heard(s, follows);
        want.remove(excludes);
        if mine != want {
            errs.push(StudioError::MixMinusMismatch {
                bus: b.id.clone(),
                follows: follows.clone(),
                missing: want.difference(&mine).cloned().collect(),
                extra: mine.difference(&want).cloned().collect(),
            });
        }
    }
}
