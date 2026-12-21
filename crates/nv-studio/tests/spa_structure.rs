//! The generated drop-in parses as SPA-JSON and has the shape PipeWire expects, without running
//! any PipeWire binary.

use nv_studio::spa_json::{self, Value};
use nv_studio::*;
use std::collections::BTreeSet;

fn studios() -> Vec<StudioConfig> {
    let mut named = StudioConfig::default_studio();
    named.channels[0].source = ChannelSource::Device {
        target: Some("alsa_input.usb-example-00.mono-fallback".into()),
        layout: Layout::Mono,
        has_dsp: true,
    };
    named.buses[1].output = BusOutput::Device {
        target: Some("alsa_output.pci-0000_00_1f.3.analog-stereo".into()),
    };
    named.channels[1].name = "Desk \"quoted\" \\ sound".into();
    vec![
        StudioConfig::default_studio(),
        StudioConfig::default_studio_software_mic(),
        named,
    ]
}

/// Every `node.name` anywhere in the tree.
fn node_names(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(kv) => {
            for (k, v) in kv {
                if k == "node.name" {
                    out.push(v.as_str().expect("node.name is a string").to_owned());
                }
                node_names(v, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|i| node_names(i, out)),
        _ => {}
    }
}

fn targets(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(kv) => {
            for (k, v) in kv {
                if k == "target.object" {
                    out.push(v.as_str().expect("target.object is a string").to_owned());
                }
                targets(v, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|i| targets(i, out)),
        _ => {}
    }
}

#[test]
fn generated_dropin_parses_and_has_pipewire_shape() {
    for s in studios() {
        let text = render_dropin(&s).unwrap();
        assert!(is_ours(&text));
        let tree = spa_json::parse(&text).expect("the drop-in is valid SPA-JSON");
        let Value::Object(top) = &tree else {
            panic!("top level is not an object")
        };
        let keys: Vec<_> = top.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["context.objects", "context.modules"]);

        for o in tree.get("context.objects").unwrap().as_array().unwrap() {
            assert_eq!(o.get("factory").unwrap().as_str(), Some("adapter"));
            let args = o.get("args").unwrap();
            assert_eq!(
                args.get("factory.name").unwrap().as_str(),
                Some("support.null-audio-sink")
            );
            assert_eq!(
                args.get("media.class").unwrap().as_str(),
                Some("Audio/Sink")
            );
        }
        for m in tree.get("context.modules").unwrap().as_array().unwrap() {
            let name = m.get("name").unwrap().as_str().unwrap();
            assert!(
                [
                    "libpipewire-module-loopback",
                    "libpipewire-module-filter-chain"
                ]
                .contains(&name),
                "{name}"
            );
            let args = m.get("args").unwrap();
            assert!(args.get("node.description").unwrap().as_str().is_some());
            for side in ["capture.props", "playback.props"] {
                let p = args.get(side).unwrap();
                assert!(matches!(p, Value::Object(_)), "{side}");
                assert_eq!(p.get("node.passive"), Some(&Value::Bool(true)));
                assert_eq!(p.get("node.latency").unwrap().as_str(), Some("256/48000"));
            }
            if name == "libpipewire-module-filter-chain" {
                let g = args.get("filter.graph").unwrap();
                assert!(!g.get("nodes").unwrap().as_array().unwrap().is_empty());
                for n in g.get("nodes").unwrap().as_array().unwrap() {
                    assert_eq!(n.get("type").unwrap().as_str(), Some("builtin"));
                    assert!(n.get("label").unwrap().as_str().unwrap().starts_with("bq_"));
                }
            }
        }

        // Node names: all ours, all unique, and the same set the plan lists.
        let mut names = Vec::new();
        node_names(&tree, &mut names);
        let set: BTreeSet<_> = names.iter().cloned().collect();
        assert_eq!(set.len(), names.len(), "duplicate node.name");
        assert!(names.iter().all(|n| n.starts_with(NODE_PREFIX)));
        let planned: BTreeSet<String> = plan(&s)
            .unwrap()
            .graph
            .objects
            .iter()
            .flat_map(|o| o.nodes.clone())
            .collect();
        assert_eq!(set, planned);

        // Every target is either one of our nodes or a device the studio names on purpose.
        let mut devices: BTreeSet<String> = BTreeSet::new();
        for c in &s.channels {
            if let ChannelSource::Device {
                target: Some(t), ..
            } = &c.source
            {
                devices.insert(t.clone());
            }
        }
        for b in &s.buses {
            if let BusOutput::Device { target: Some(t) } = &b.output {
                devices.insert(t.clone());
            }
        }
        let mut ts = Vec::new();
        targets(&tree, &mut ts);
        for t in ts {
            assert!(
                set.contains(&t) || devices.contains(&t),
                "dangling target {t}"
            );
        }
    }
}

#[test]
fn quoted_names_survive_the_round_trip() {
    let s = &studios()[2];
    let tree = spa_json::parse(&render_dropin(s).unwrap()).unwrap();
    let first = &tree.get("context.objects").unwrap().as_array().unwrap()[1];
    assert_eq!(
        first
            .get("args")
            .unwrap()
            .get("node.description")
            .unwrap()
            .as_str(),
        Some("Norse Voice Desk \"quoted\" \\ sound")
    );
}

#[test]
fn mix_minus_bus_has_no_send_from_the_caller() {
    let tree = spa_json::parse(&render_dropin(&StudioConfig::default_studio()).unwrap()).unwrap();
    let mut names = Vec::new();
    node_names(&tree, &mut names);
    assert!(names.contains(&"norse_voice.send.chat.stream".to_string()));
    assert!(
        !names
            .iter()
            .any(|n| n.starts_with("norse_voice.send.chat.chat_mix"))
    );
    assert!(names.contains(&"norse_voice.out.chat_mix".to_string()));
}
