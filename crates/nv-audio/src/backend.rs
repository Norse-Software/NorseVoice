//! The trait the engine is written against, so that tests run without PipeWire.

use crate::monitor::OutputInfo;
use crate::proto::Target;
use std::collections::BTreeMap;
use std::fmt;

/// What went wrong, in plain English (it is shown to the person).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioError(pub String);

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AudioError {}

/// What the backend is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendInfo {
    /// `"pipewire"` or `"fake"`.
    pub name: &'static str,
    /// The PipeWire version (of the server), when there is one.
    pub version: Option<String>,
}

/// A source node in the audio graph, with every property the graph gives for it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Node {
    /// The graph's object id.
    pub id: u32,
    /// `node.name`: what a stream targets.
    pub name: String,
    /// Input channels on this source, when known (`audio.channels`, `audio.position`, or output
    /// ports).
    pub channels: Option<u16>,
    /// The node's properties.
    pub props: BTreeMap<String, String>,
    /// The properties of the node's device (`device.vendor.id`, `device.sysfs.path`, ...), empty
    /// when it has none.
    pub device_props: BTreeMap<String, String>,
}

impl Node {
    /// PipeWire `object.serial`, when present and a valid integer.
    pub fn serial(&self) -> Option<u64> {
        self.props
            .get("object.serial")
            .and_then(|s| s.trim().parse::<u64>().ok())
    }

    /// Human-readable description (`node.description`, else `node.nick`, else `name`).
    pub fn description(&self) -> &str {
        self.props
            .get("node.description")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.props.get("node.nick").filter(|s| !s.trim().is_empty()))
            .map(String::as_str)
            .unwrap_or(&self.name)
    }

    /// Input channel count from PipeWire's ports or properties (`audio.channels`, `audio.position`).
    pub fn channel_count(&self) -> Option<u16> {
        self.channels.or_else(|| channels_from_props(&self.props))
    }

    /// True when this node belongs to the USB device `(vendor, product, port)`: the same vendor
    /// and product (`device.vendor.id`, `device.product.id`), and its sysfs path
    /// (`device.sysfs.path`) goes through the same port (`.../3-2:1.0/sound/card2` for port
    /// `3-2`). Two identical devices are told apart by the port, never by name. These are the
    /// properties PipeWire's ALSA monitor puts on a USB sound card's device object (seen on
    /// PipeWire 1.6; H4 in research 04 for older versions).
    pub fn matches_usb(&self, vendor: u16, product: u16, port: &str) -> bool {
        // The device's properties, else the node's own (some graphs copy them onto the node).
        let prop = |key: &str| self.device_props.get(key).or_else(|| self.props.get(key));
        let hex = |key: &str| {
            prop(key).and_then(|v| u16::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok())
        };
        let on_port = prop("device.sysfs.path").is_some_and(|p| {
            p.split('/').any(|part| {
                part.strip_prefix(port)
                    .is_some_and(|rest| rest.starts_with(':'))
            })
        });
        hex("device.vendor.id") == Some(vendor)
            && hex("device.product.id") == Some(product)
            && on_port
    }

    /// True when this is the engine's own "Norse Voice Mix" source (D17.54). The engine never
    /// captures it: that would feed the mix back into itself.
    pub fn is_own_mix(&self) -> bool {
        self.name == crate::voice_mix::VOICE_MIX_NODE
            || self.props.get("node.name").map(String::as_str)
                == Some(crate::voice_mix::VOICE_MIX_NODE)
    }

    /// True when this node matches `target`: either a generic PipeWire node (`Target::Node`) or
    /// the optional USB device overlay (`Target::Usb`). The engine's own mix node never matches.
    pub fn matches(&self, target: &Target) -> bool {
        if self.is_own_mix() {
            return false;
        }
        match target {
            Target::Usb {
                vendor,
                product,
                port,
            } => self.matches_usb(*vendor, *product, port),
            Target::Node { name, serial } => {
                !name.is_empty()
                    && self.name == *name
                    && serial.is_none_or(|s| self.serial() == Some(s))
            }
            Target::Synthetic => false,
        }
    }
}

/// Extracts channel count from `audio.channels` or `audio.position` in node properties.
pub(crate) fn channels_from_props(props: &BTreeMap<String, String>) -> Option<u16> {
    if let Some(ch) = props
        .get("audio.channels")
        .and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|&c| c > 0)
    {
        return Some(ch);
    }
    let pos = props.get("audio.position")?.trim();
    let inner = pos.trim_start_matches('[').trim_end_matches(']').trim();
    if inner.is_empty() {
        return None;
    }
    let count = inner
        .split([',', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .count();
    u16::try_from(count).ok().filter(|&c| c > 0)
}

/// Picks the single source node matching `target`, returning a plain-English error when missing or
/// ambiguous.
/// The engine's own mix node is never a candidate (see [`Node::is_own_mix`]).
pub fn select_node<'a>(nodes: &'a [Node], target: &Target) -> Result<&'a Node, AudioError> {
    let found: Vec<&Node> = nodes.iter().filter(|n| n.matches(target)).collect();
    match &found[..] {
        [one] => Ok(one),
        [] => Err(AudioError(match target {
            Target::Usb { .. } => {
                "PipeWire has no audio input for this device (is its sound card switched off in \
                 the sound settings?)"
                    .into()
            }
            Target::Node {
                name,
                serial: Some(serial),
            } => format!(
                "PipeWire has no audio source called {name:?} with serial {serial} (is it \
                 unplugged or switched off?)"
            ),
            Target::Node { name, serial: None } => format!(
                "PipeWire has no audio source called {name:?} (is it unplugged or switched off?)"
            ),
            Target::Synthetic => "a simulated device has no PipeWire node".into(),
        })),
        _ => Err(AudioError(match target {
            Target::Usb { .. } => {
                "this device has more than one audio input in PipeWire, and Norse Voice cannot \
                 tell yet which one is the microphone"
                    .into()
            }
            Target::Node { name, .. } => format!(
                "PipeWire has more than one audio source called {name:?}; choose one by serial"
            ),
            Target::Synthetic => "multiple PipeWire nodes matched".into(),
        })),
    }
}

/// The format of an open capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    /// Frames per second.
    pub rate: u32,
    /// Interleaved channels.
    pub channels: u16,
}

/// An open capture: interleaved `f32` samples, read without blocking.
pub trait Capture: Send {
    /// The format, once it is known (PipeWire tells it after linking).
    fn format(&self) -> Option<Format>;

    /// Appends every sample that arrived since the last call to `out` (interleaved, whole frames).
    /// Never blocks. `Err` when the capture ended (the device went away); the text says why.
    fn read(&mut self, out: &mut Vec<f32>) -> Result<(), AudioError>;

    /// Frames that were lost after what the last [`Self::read`] gave, because nobody read for too
    /// long. Counted once.
    fn take_lost_frames(&mut self) -> u64 {
        0
    }

    /// The graph node read from (`node.name`), when there is one.
    fn node(&self) -> Option<String> {
        None
    }

    /// Actual graph buffer quantum in frames observed on this capture stream, when known.
    fn actual_quantum(&self) -> Option<u32> {
        None
    }

    /// True when real-time scheduling (`RT_PROCESS` / `SCHED_FIFO` or `SCHED_RR`) is verified
    /// active on the audio data thread.
    fn realtime_active(&self) -> bool {
        false
    }
}

/// An open live-monitoring playback sink reading stereo `f32` samples from an `rtrb` ring.
pub trait MonitorSink: Send {
    /// Inspected metadata, kind (`Headphones`, `Speaker`, `Unknown`), and warnings for this sink.
    fn output_info(&self) -> OutputInfo;

    /// Playback stream format (`SAMPLE_RATE` Hz, stereo).
    fn format(&self) -> Format;

    /// Requested buffer quantum in frames (`256` default, or `128` for "Lower delay").
    fn requested_quantum(&self) -> u32 {
        crate::monitor::DEFAULT_MONITOR_QUANTUM
    }

    /// Actual buffer quantum in frames observed from the audio backend, when known.
    fn actual_quantum(&self) -> Option<u32> {
        None
    }

    /// True when real-time scheduling (`RT_PROCESS` / `SCHED_FIFO` or `SCHED_RR`) is active.
    fn realtime_active(&self) -> bool {
        false
    }

    /// Estimated playback stream latency in milliseconds, when known.
    fn latency_ms(&self) -> Option<f32> {
        self.output_info().latency_ms.map(|ms| ms as f32)
    }

    /// Number of audio callbacks/pulls that experienced a ringbuffer underrun.
    fn underruns(&self) -> u64 {
        0
    }

    /// True when the underlying playback stream ended or disconnected unexpectedly.
    fn is_ended(&self) -> bool {
        false
    }

    /// Pulls interleaved stereo frames into `out` (zero-padded on underrun).
    /// Used by [`crate::fake::FakeMonitorSink`] in deterministic tests without PipeWire; returns
    /// `0` on the real PipeWire backend because PipeWire's RT thread owns the consumer.
    fn pull_into(&mut self, _out: &mut [f32]) -> usize {
        0
    }
}

/// The engine's published "Norse Voice Mix" source (D17.54): a stereo `f32` output node whose
/// real-time callback reads from an `rtrb` ring (zero-padded when it runs dry).
pub trait VirtualSource: Send {
    /// The node's `node.name`.
    fn node_name(&self) -> String;

    /// True when the node went away (PipeWire stopped it).
    fn is_ended(&self) -> bool {
        false
    }

    /// Callbacks that found the ring short and padded with silence.
    fn underruns(&self) -> u64 {
        0
    }
}

/// An audio system the engine can read from and monitor to.
pub trait AudioBackend: Send {
    /// Its name and version.
    fn info(&self) -> BackendInfo;

    /// The source nodes of the graph.
    fn nodes(&mut self) -> Result<Vec<Node>, AudioError>;

    /// Opens a capture of `target`'s audio.
    fn open(&mut self, target: &Target) -> Result<Box<dyn Capture>, AudioError>;

    /// Available output sinks with headphone/speaker and Bluetooth classification.
    fn outputs(&mut self) -> Result<Vec<OutputInfo>, AudioError> {
        Ok(Vec::new())
    }

    /// The current default output sink, or the selected `sink_name` when specified.
    fn inspect_output(
        &mut self,
        sink_name: Option<&str>,
    ) -> Result<Option<OutputInfo>, AudioError> {
        let outputs = self.outputs()?;
        if let Some(name) = sink_name {
            return Ok(outputs
                .into_iter()
                .find(|o| o.sink_name.as_deref() == Some(name)));
        }
        Ok(outputs
            .iter()
            .find(|o| o.is_default)
            .cloned()
            .or_else(|| outputs.into_iter().next()))
    }

    /// Opens a low-latency stereo monitoring playback stream consuming from `ring`.
    fn open_monitor(
        &mut self,
        _sink_name: Option<&str>,
        _ring: rtrb::Consumer<f32>,
    ) -> Result<Box<dyn MonitorSink>, AudioError> {
        Err(AudioError(
            "live monitoring output is not supported by this backend".into(),
        ))
    }

    /// Opens a low-latency stereo monitoring playback stream with an explicit requested quantum
    /// (`256` default, or `128` for "Lower delay" when real-time scheduling is active).
    fn open_monitor_with_quantum(
        &mut self,
        sink_name: Option<&str>,
        ring: rtrb::Consumer<f32>,
        _quantum: u32,
    ) -> Result<Box<dyn MonitorSink>, AudioError> {
        self.open_monitor(sink_name, ring)
    }

    /// True when real-time scheduling (`RT_PROCESS` / `SCHED_FIFO` or `SCHED_RR`) is available
    /// for low-latency (`128` quantum) monitoring.
    fn realtime_available(&self) -> bool {
        false
    }

    /// Publishes a stereo 48 kHz `Audio/Source` node called `name` (shown as `description`) that
    /// plays what is pushed into `ring`. It is never linked anywhere by the engine and never made
    /// the default source; other programs choose it themselves.
    fn open_virtual_source(
        &mut self,
        _name: &str,
        _description: &str,
        _ring: rtrb::Consumer<f32>,
    ) -> Result<Box<dyn VirtualSource>, AudioError> {
        Err(AudioError(
            "this audio backend cannot publish the Norse Voice Mix source".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(vendor: &str, product: &str, sysfs: &str) -> Node {
        let mut n = Node::default();
        for (k, v) in [
            ("device.vendor.id", vendor),
            ("device.product.id", product),
            ("device.sysfs.path", sysfs),
        ] {
            n.device_props.insert(k.into(), v.into());
        }
        n
    }

    #[test]
    fn a_node_matches_only_its_own_usb_device_and_port() {
        let target = Target::Usb {
            vendor: 0x19f7,
            product: 0x006a,
            port: "3-2".into(),
        };
        let path = "/devices/pci0000:00/0000:00:14.0/usb3/3-2/3-2:1.0/sound/card2";
        assert!(node("0x19f7", "0x006a", path).matches(&target));
        // Another port (3-21 starts like 3-2), another product, another vendor.
        let other = "/devices/pci0000:00/0000:00:14.0/usb3/3-21/3-21:1.0/sound/card3";
        assert!(!node("0x19f7", "0x006a", other).matches(&target));
        assert!(!node("0x19f7", "0x004a", path).matches(&target));
        assert!(!node("0x046d", "0x006a", path).matches(&target));
        assert!(!Node::default().matches(&target));
        assert!(!node("0x19f7", "0x006a", path).matches(&Target::Synthetic));
    }

    #[test]
    fn a_node_matches_by_pipewire_name_and_optional_serial() {
        let mut generic = Node {
            id: 10,
            name: "alsa_input.pci-0000_00_1f.3.analog-stereo".into(),
            ..Node::default()
        };
        generic
            .props
            .insert("node.description".into(), "Built-in Audio".into());
        generic.props.insert("object.serial".into(), "42".into());
        generic
            .props
            .insert("audio.position".into(), "FL,FR".into());

        assert_eq!(generic.serial(), Some(42));
        assert_eq!(generic.description(), "Built-in Audio");
        assert_eq!(generic.channel_count(), Some(2));

        assert!(generic.matches(&Target::Node {
            name: "alsa_input.pci-0000_00_1f.3.analog-stereo".into(),
            serial: None,
        }));
        assert!(generic.matches(&Target::Node {
            name: "alsa_input.pci-0000_00_1f.3.analog-stereo".into(),
            serial: Some(42),
        }));
        assert!(!generic.matches(&Target::Node {
            name: "alsa_input.pci-0000_00_1f.3.analog-stereo".into(),
            serial: Some(99),
        }));
        assert!(!generic.matches(&Target::Node {
            name: "other".into(),
            serial: None,
        }));
        assert!(!generic.matches(&Target::Node {
            name: String::new(),
            serial: None,
        }));
    }

    #[test]
    fn select_node_handles_missing_and_ambiguous_sources() {
        let mut a = Node {
            id: 1,
            name: "dup-mic".into(),
            channels: Some(1),
            ..Node::default()
        };
        a.props.insert("object.serial".into(), "10".into());
        let mut b = a.clone();
        b.id = 2;
        b.props.insert("object.serial".into(), "11".into());
        let nodes = vec![a, b];

        let err = select_node(
            &nodes,
            &Target::Node {
                name: "dup-mic".into(),
                serial: None,
            },
        )
        .unwrap_err();
        assert!(err.0.contains("more than one"), "{err}");

        let picked = select_node(
            &nodes,
            &Target::Node {
                name: "dup-mic".into(),
                serial: Some(11),
            },
        )
        .unwrap();
        assert_eq!(picked.id, 2);

        let err = select_node(
            &nodes,
            &Target::Node {
                name: "missing".into(),
                serial: None,
            },
        )
        .unwrap_err();
        assert!(err.0.contains("missing"), "{err}");
    }

    #[test]
    fn the_engines_own_mix_node_never_matches_any_target() {
        let mut own = Node {
            id: 77,
            name: crate::voice_mix::VOICE_MIX_NODE.into(),
            channels: Some(2),
            ..Node::default()
        };
        own.props
            .insert("node.name".into(), crate::voice_mix::VOICE_MIX_NODE.into());
        own.device_props
            .insert("device.vendor.id".into(), "0x19f7".into());
        assert!(own.is_own_mix());
        let by_name = Target::Node {
            name: crate::voice_mix::VOICE_MIX_NODE.into(),
            serial: None,
        };
        assert!(!own.matches(&by_name));
        let err = select_node(std::slice::from_ref(&own), &by_name).unwrap_err();
        assert!(err.0.contains("no audio source"), "{err}");
    }

    #[test]
    fn node_description_and_channels_fall_back_cleanly() {
        let mut n = Node {
            id: 5,
            name: "bluez_input.11_22".into(),
            ..Node::default()
        };
        assert_eq!(n.description(), "bluez_input.11_22");
        assert_eq!(n.channel_count(), None);

        n.props.insert("node.nick".into(), "Headset".into());
        n.props.insert("audio.channels".into(), "1".into());
        assert_eq!(n.description(), "Headset");
        assert_eq!(n.channel_count(), Some(1));
    }
}
