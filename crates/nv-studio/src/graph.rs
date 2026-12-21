//! From a validated [`StudioConfig`] to the PipeWire objects and links that carry it.
//!
//! One function ([`build`]) decides every object; the drop-in renderer and the dry-run plan both
//! read its result, so they cannot disagree.
//!
//! Every channel is a sink node (`norse_voice.ch.<id>`): applications play into it, or an input
//! stage (`norse_voice.in.<id>`, a loopback, or `norse_voice.fx.<id>`, a filter-chain with the mic
//! effects) feeds it from a device or a bus. Channel gain and mute are that sink's volume and
//! mute. Every send is a loopback (`norse_voice.send.<from>.<bus>`) from the channel sink's
//! monitor to the bus; its volume is the send level. A bus is a loopback whose capture side is a
//! sink (`norse_voice.bus.<id>`) and whose playback side (`norse_voice.out.<id>`) is a virtual
//! source or a stream to an output device; an internal bus is a plain sink.

use crate::model::*;
use crate::spa_json::Value;
use crate::{NODE_PREFIX, PRODUCT};

/// What kind of PipeWire object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    /// `support.null-audio-sink` in `context.objects`.
    NullSink,
    /// `libpipewire-module-loopback` in `context.modules`.
    Loopback,
    /// `libpipewire-module-filter-chain` in `context.modules`.
    FilterChain,
}

impl ObjectKind {
    /// Short name for the plan.
    pub fn label(self) -> &'static str {
        match self {
            ObjectKind::NullSink => "null-sink",
            ObjectKind::Loopback => "loopback",
            ObjectKind::FilterChain => "filter-chain",
        }
    }
}

/// One object the drop-in creates.
#[derive(Clone, Debug, PartialEq)]
pub struct Object {
    /// Kind.
    pub kind: ObjectKind,
    /// The node names it creates (capture side first for loopbacks and filter-chains).
    pub nodes: Vec<String>,
    /// `node.description` of the node people see.
    pub description: String,
    /// What it is for, in plain English.
    pub purpose: String,
    /// The SPA-JSON entry (for `context.objects` or `context.modules`).
    pub spa: Value,
}

/// One link WirePlumber makes from the properties in the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// Output side: a node name, `@default-source`, or a sink's monitor (`<node>:monitor`).
    pub from: String,
    /// Input side: a node name, `@default-sink`, or `@consumer` (whichever program records it).
    pub to: String,
    /// True when the link does not keep the graph running by itself (D3 zero idle cost).
    pub passive: bool,
}

/// A level the service sets at runtime (node `Props`: `volume`, `mute`).
#[derive(Clone, Debug, PartialEq)]
pub struct Level {
    /// The node.
    pub node: String,
    /// Linear volume.
    pub volume: f32,
    /// Muted.
    pub mute: bool,
    /// Why (for the plan).
    pub what: String,
}

/// Everything the studio consists of.
#[derive(Clone, Debug, PartialEq)]
pub struct Graph {
    /// Objects, in file order (sinks first, then modules).
    pub objects: Vec<Object>,
    /// Links, in a stable order.
    pub links: Vec<Link>,
}

/// Node name of a channel sink.
pub fn channel_node(id: &str) -> String {
    format!("{NODE_PREFIX}ch.{id}")
}

/// Node name of a bus sink (where sends play into).
pub fn bus_node(id: &str) -> String {
    format!("{NODE_PREFIX}bus.{id}")
}

/// Node name of a bus output (the virtual source, or the stream to the headphones).
pub fn bus_out_node(id: &str) -> String {
    format!("{NODE_PREFIX}out.{id}")
}

/// Node names of a send: (capture, playback). The playback node carries the send level.
pub fn send_nodes(from: &str, bus: &str) -> (String, String) {
    let base = format!("{NODE_PREFIX}send.{from}.{bus}");
    (base.clone(), format!("{base}.out"))
}

/// The sink node a send or bus-fed channel reads from (its monitor).
fn source_sink_node(s: &StudioConfig, id: &str) -> String {
    if s.channel(id).is_some() {
        channel_node(id)
    } else {
        bus_node(id)
    }
}

fn kv(k: &str, v: Value) -> (String, Value) {
    (k.to_owned(), v)
}

fn shown(name: &str) -> String {
    format!("{PRODUCT} {name}")
}

/// Properties every stream of ours carries.
fn stream_props(s: &StudioConfig, name: &str, positions: Layout) -> Vec<(String, Value)> {
    vec![
        kv("node.name", Value::str(name)),
        kv("audio.position", positions_value(positions)),
        kv(
            "node.latency",
            Value::str(format!("{}/{}", s.quantum, s.rate)),
        ),
        kv("node.passive", Value::Bool(true)),
    ]
}

fn positions_value(l: Layout) -> Value {
    match l {
        Layout::Mono => Value::Array(vec![Value::str("MONO")]),
        Layout::Stereo => Value::Array(vec![Value::str("FL"), Value::str("FR")]),
    }
}

fn null_sink(name: &str, description: &str) -> Value {
    Value::Object(vec![
        kv("factory", Value::str("adapter")),
        kv(
            "args",
            Value::Object(vec![
                kv("factory.name", Value::str("support.null-audio-sink")),
                kv("node.name", Value::str(name)),
                kv("node.description", Value::str(description)),
                kv("media.class", Value::str("Audio/Sink")),
                kv("audio.position", positions_value(Layout::Stereo)),
                kv("monitor.channel-volumes", Value::Bool(true)),
            ]),
        ),
    ])
}

fn module(name: &str, args: Vec<(String, Value)>) -> Value {
    Value::Object(vec![
        kv("name", Value::str(name)),
        kv("args", Value::Object(args)),
    ])
}

fn loopback(
    description: &str,
    capture: Vec<(String, Value)>,
    playback: Vec<(String, Value)>,
) -> Value {
    module(
        "libpipewire-module-loopback",
        vec![
            kv("node.description", Value::str(description)),
            kv("capture.props", Value::Object(capture)),
            kv("playback.props", Value::Object(playback)),
        ],
    )
}

/// Adds `target.object` (and no fallback to the default when it is gone) to stream properties.
fn target(props: &mut Vec<(String, Value)>, node: &str, fixed: bool) {
    props.push(kv("target.object", Value::str(node)));
    if fixed {
        props.push(kv("node.dont-fallback", Value::Bool(true)));
        props.push(kv("node.dont-move", Value::Bool(true)));
    }
}

fn effect_node(i: usize, e: &Effect) -> Value {
    let (label, freq, q, gain) = match *e {
        Effect::HighPass { freq } => ("bq_highpass", freq, 0.707, 0.0),
        Effect::LowShelf { freq, gain_db } => ("bq_lowshelf", freq, 0.707, gain_db),
        Effect::Peaking { freq, q, gain_db } => ("bq_peaking", freq, q, gain_db),
        Effect::HighShelf { freq, gain_db } => ("bq_highshelf", freq, 0.707, gain_db),
    };
    Value::Object(vec![
        kv("type", Value::str("builtin")),
        kv("name", Value::str(format!("fx{}", i + 1))),
        kv("label", Value::str(label)),
        kv(
            "control",
            Value::Object(vec![
                kv("Freq", Value::num(freq)),
                kv("Q", Value::num(q)),
                kv("Gain", Value::num(gain)),
            ]),
        ),
    ])
}

/// Builds the objects and links. The studio must be valid ([`crate::validate`]).
pub fn build(s: &StudioConfig) -> Graph {
    let mut sinks = Vec::new();
    let mut modules = Vec::new();
    let mut links = Vec::new();

    // Channels.
    for c in &s.channels {
        let ch = channel_node(&c.id);
        let (desc, purpose) = match c.source {
            ChannelSource::AppSink => (
                shown(&c.name),
                format!("channel {}: programs play into it", c.id),
            ),
            _ => (
                format!("{} (channel)", shown(&c.name)),
                format!("channel {}: strip fed by its input stage", c.id),
            ),
        };
        sinks.push(Object {
            kind: ObjectKind::NullSink,
            nodes: vec![ch.clone()],
            description: desc.clone(),
            purpose,
            spa: null_sink(&ch, &desc),
        });
        if matches!(c.source, ChannelSource::AppSink) {
            links.push(Link {
                from: "@programs".into(),
                to: ch.clone(),
                passive: false,
            });
        }

        let (from, capture_layout, fixed) = match &c.source {
            ChannelSource::AppSink => continue,
            ChannelSource::Device { target, layout, .. } => (
                target
                    .clone()
                    .unwrap_or_else(|| "@default-source".to_owned()),
                *layout,
                target.is_some(),
            ),
            ChannelSource::Bus { bus } => (bus_node(bus), Layout::Stereo, true),
        };
        let is_bus = matches!(c.source, ChannelSource::Bus { .. });
        let fx = !c.effects.is_empty();
        let base = if fx {
            format!("{NODE_PREFIX}fx.{}", c.id)
        } else {
            format!("{NODE_PREFIX}in.{}", c.id)
        };
        let out = format!("{base}.out");
        let mut capture = stream_props(s, &base, capture_layout);
        if is_bus {
            capture.push(kv("stream.capture.sink", Value::Bool(true)));
        }
        if !from.starts_with('@') {
            target(&mut capture, &from, fixed);
        }
        let mut playback = stream_props(s, &out, Layout::Stereo);
        target(&mut playback, &ch, true);
        let input_desc = format!("{} input", shown(&c.name));
        let (kind, spa, purpose) = if fx {
            let mut nodes = Vec::new();
            let mut fx_links = Vec::new();
            for (i, e) in c.effects.iter().enumerate() {
                nodes.push(effect_node(i, e));
                if i > 0 {
                    fx_links.push(Value::Object(vec![
                        kv("output", Value::str(format!("fx{i}:Out"))),
                        kv("input", Value::str(format!("fx{}:In", i + 1))),
                    ]));
                }
            }
            // The effect graph is mono; the filter-chain runs one copy per channel.
            let channels = match capture_layout {
                Layout::Mono => 1,
                Layout::Stereo => 2,
            };
            capture.retain(|(k, _)| k != "audio.position");
            playback.retain(|(k, _)| k != "audio.position");
            let args = vec![
                kv("node.description", Value::str(&input_desc)),
                kv("media.name", Value::str(&input_desc)),
                kv(
                    "filter.graph",
                    Value::Object(vec![
                        kv("nodes", Value::Array(nodes)),
                        kv("links", Value::Array(fx_links)),
                    ]),
                ),
                kv("audio.channels", Value::int(channels)),
                kv("audio.position", positions_value(capture_layout)),
                kv("capture.props", Value::Object(capture)),
                kv("playback.props", Value::Object(playback)),
            ];
            (
                ObjectKind::FilterChain,
                module("libpipewire-module-filter-chain", args),
                format!(
                    "channel {}: input with software effects ({})",
                    c.id,
                    c.effects.len()
                ),
            )
        } else {
            (
                ObjectKind::Loopback,
                loopback(&input_desc, capture, playback),
                format!("channel {}: input stage", c.id),
            )
        };
        modules.push(Object {
            kind,
            nodes: vec![base.clone(), out.clone()],
            description: input_desc,
            purpose,
            spa,
        });
        let from_ep = if is_bus {
            format!("{from}:monitor")
        } else {
            from
        };
        links.push(Link {
            from: from_ep,
            to: base,
            passive: true,
        });
        links.push(Link {
            from: out,
            to: ch,
            passive: true,
        });
    }

    // Buses, then their sends.
    for b in &s.buses {
        let sink = bus_node(&b.id);
        match &b.output {
            BusOutput::Internal => {
                let desc = format!("{} (bus)", shown(&b.name));
                sinks.push(Object {
                    kind: ObjectKind::NullSink,
                    nodes: vec![sink.clone()],
                    description: desc.clone(),
                    purpose: format!("bus {}: internal mix", b.id),
                    spa: null_sink(&sink, &desc),
                });
            }
            output => {
                let out = bus_out_node(&b.id);
                let mut capture = stream_props(s, &sink, Layout::Stereo);
                capture.insert(1, kv("media.class", Value::str("Audio/Sink")));
                capture.insert(
                    2,
                    kv(
                        "node.description",
                        Value::str(format!("{} (bus)", shown(&b.name))),
                    ),
                );
                let mut playback = stream_props(s, &out, Layout::Stereo);
                let (purpose, to) = match output {
                    BusOutput::VirtualSource => {
                        playback.insert(1, kv("media.class", Value::str("Audio/Source")));
                        playback.insert(2, kv("node.description", Value::str(shown(&b.name))));
                        (
                            format!("bus {}: a microphone other programs can pick", b.id),
                            "@consumer".to_owned(),
                        )
                    }
                    BusOutput::Device { target: t } => {
                        if let Some(t) = t {
                            target(&mut playback, t, true);
                        }
                        (
                            format!("bus {}: to an output device", b.id),
                            t.clone().unwrap_or_else(|| "@default-sink".to_owned()),
                        )
                    }
                    BusOutput::Internal => unreachable!(),
                };
                modules.push(Object {
                    kind: ObjectKind::Loopback,
                    nodes: vec![sink.clone(), out.clone()],
                    description: shown(&b.name),
                    purpose,
                    spa: loopback(&shown(&b.name), capture, playback),
                });
                links.push(Link {
                    from: out,
                    to,
                    passive: true,
                });
            }
        }
    }
    for b in &s.buses {
        for send in &b.inputs {
            let (cap, play) = send_nodes(&send.from, &b.id);
            let src = source_sink_node(s, &send.from);
            let mut capture = stream_props(s, &cap, Layout::Stereo);
            capture.push(kv("stream.capture.sink", Value::Bool(true)));
            target(&mut capture, &src, true);
            let mut playback = stream_props(s, &play, Layout::Stereo);
            target(&mut playback, &bus_node(&b.id), true);
            let desc = format!("{} send {} to {}", PRODUCT, send.from, b.id);
            modules.push(Object {
                kind: ObjectKind::Loopback,
                nodes: vec![cap.clone(), play.clone()],
                description: desc.clone(),
                purpose: format!("send {} -> bus {}", send.from, b.id),
                spa: loopback(&desc, capture, playback),
            });
            links.push(Link {
                from: format!("{src}:monitor"),
                to: cap,
                passive: true,
            });
            links.push(Link {
                from: play,
                to: bus_node(&b.id),
                passive: true,
            });
        }
    }

    sinks.extend(modules);
    Graph {
        objects: sinks,
        links,
    }
}

/// Decibels to linear amplitude.
pub fn db_to_linear(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// The levels the service sets on the nodes (never written into the file). Solo: while any
/// channel is soloed, sends from channels that are not soloed are muted on listen buses (buses to
/// an output device); the stream and mix-minus buses are never affected by solo.
pub fn levels(s: &StudioConfig) -> Vec<Level> {
    let solo = s.channels.iter().any(|c| c.solo);
    let mut out = Vec::new();
    for c in &s.channels {
        out.push(Level {
            node: channel_node(&c.id),
            volume: db_to_linear(c.gain_db),
            mute: c.mute,
            what: format!("channel {} gain {:+.1} dB", c.id, c.gain_db),
        });
    }
    for b in &s.buses {
        let listen = matches!(b.output, BusOutput::Device { .. });
        for send in &b.inputs {
            let soloed_out = solo && listen && s.channel(&send.from).is_some_and(|c| !c.solo);
            out.push(Level {
                node: send_nodes(&send.from, &b.id).1,
                volume: db_to_linear(send.gain_db),
                mute: soloed_out,
                what: format!(
                    "send {} -> {} {:+.1} dB{}",
                    send.from,
                    b.id,
                    send.gain_db,
                    if soloed_out { " (solo)" } else { "" }
                ),
            });
        }
    }
    out
}
