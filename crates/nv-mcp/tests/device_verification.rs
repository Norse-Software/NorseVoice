//! What the assistant may do with a device is what the safety layer allows, end to end (F21,
//! D17.50): the assistant asks the service, which has devices that act like real hardware
//! (`nv-sim`), so unverified settings, settings with no write path, the PodMic USB's mute and
//! firmware we have not tested are all refused, and gain goes to the (made-up) sound card. A plain simulated device skips those checks, so
//! only these tests prove the rules. Nothing here opens a real device.

use norse_rustguard::{GuardBuilder, LogConfig};
use nv_core::Value;
use nv_daemon::server::Listener;
use nv_daemon::service::Service;
use nv_mcp::NorseVoiceMcp;
use rmcp::model::CallToolResult;
use serde_json::{Map, Value as J, json};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn call(mcp: &NorseVoiceMcp, tool: &str, a: J) -> (bool, String) {
    let J::Object(m) = a else { panic!("object") };
    let m: Map<String, J> = m;
    let r: CallToolResult = mcp.call_tool_blocking(tool, Some(&m));
    let text = r
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    (r.is_error != Some(true), text)
}

/// The service on a temporary socket, served in a thread until this is dropped.
struct Served {
    socket: std::path::PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    _dir: tempfile::TempDir,
}

impl Served {
    fn start(service: Arc<Service>, dir: tempfile::TempDir) -> Served {
        let socket = dir.path().join("daemon.sock");
        let listener = Listener::bind(&socket, false).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                listener.serve(&service, &stop);
                service.remove_all();
                drop(listener);
            })
        };
        Served {
            socket,
            stop,
            thread: Some(thread),
            _dir: dir,
        }
    }

    fn mcp(&self) -> NorseVoiceMcp {
        NorseVoiceMcp::new(Some(self.socket.clone()))
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn service(dir: &tempfile::TempDir, tag: &str) -> Arc<Service> {
    let guard = GuardBuilder::new(tag)
        .log(LogConfig::off())
        .start_detached();
    Service::new(
        nv_guard::Sentinel::new(guard),
        Some(nv_profile::Store::new(dir.path().join("profiles"))),
        None,
    )
}

#[test]
fn a_podmic_usb_gets_only_what_was_written_from_linux_and_its_mute_is_only_shown() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(&dir, "nv-mcp-podmic-verified-test");
    let sim = nv_sim::SimDevice::pretending_real(&nv_drivers::models::PODMIC_USB);
    let wheel = sim.handle();
    let podmic = svc.add_sim_as_hardware(sim);
    let served = Served::start(Arc::clone(&svc), dir);
    let mcp = served.mcp();

    // Write-verified: the high-pass filter (and the compressor ratio).
    let (ok, text) = call(
        &mcp,
        "set_setting",
        json!({ "device": podmic, "param": "hpf.enabled", "value": true }),
    );
    assert!(ok, "{text}");
    // Gain: the sound card's capture volume (40 dB is raw 18), at most 6 dB per call.
    let (ok, text) = call(
        &mcp,
        "set_setting",
        json!({ "device": podmic, "param": "input.gain", "value": 46 }),
    );
    assert!(ok, "{text}");
    assert_eq!(wheel.card().raw("Mic Capture Volume"), Some(vec![24]));
    let (ok, text) = call(
        &mcp,
        "set_setting",
        json!({ "device": podmic, "param": "input.gain", "value": 63 }),
    );
    assert!(!ok, "a 17 dB jump was written: {text}");
    // Everything Central sets was written from Linux (D17.53): the noise gate too.
    let (ok, text) = call(
        &mcp,
        "set_setting",
        json!({ "device": podmic, "param": "gate.enabled", "value": true }),
    );
    assert!(ok, "{text}");
    // Unverified (not in Central): refused, and nothing is written.
    let (ok, text) = call(
        &mcp,
        "set_setting",
        json!({ "device": podmic, "param": "monitor.mix", "value": 40 }),
    );
    assert!(!ok, "monitor.mix was written: {text}");
    assert!(text.contains("not writable"), "{text}");
    // Mute: shown, never written, and the assistant is told why.
    wheel.set("input.mute", Value::Bool(true));
    let (ok, text) = call(&mcp, "mute", json!({ "device": podmic, "on": false }));
    assert!(!ok, "mute was written: {text}");
    assert!(
        text.contains("wheel") && text.contains("muted now"),
        "{text}"
    );
    assert_eq!(
        wheel.writes(),
        [
            ("hpf.enabled", Value::Bool(true)),
            ("input.gain", Value::Number(46.0)),
            ("gate.enabled", Value::Bool(true))
        ],
        "only the verified writes"
    );

    let (ok, text) = call(&mcp, "get_device_state", json!({ "device": podmic }));
    assert!(ok, "{text}");
    let state: J = serde_json::from_str(&text).unwrap();
    let settings = state["settings"].as_array().unwrap();
    let get = |id: &str| settings.iter().find(|p| p["id"] == id).unwrap().clone();
    assert_eq!(get("input.mute")["value"], true);
    assert_eq!(get("input.mute")["writable"], false);
    assert_eq!(get("input.mute")["verification"], "read-verified");
    assert_eq!(get("comp.ratio")["writable"], true);
    assert_eq!(get("input.gain")["writable"], true);
    assert_eq!(get("input.gain")["value"], 46.0);
    assert_eq!(get("gate.threshold")["writable"], true);
    assert_eq!(get("processing.mode")["writable"], true);
    assert_eq!(
        get("monitor.direct")["value"],
        J::Null,
        "unverified: not even read"
    );
    // A PodMic USB keeps its own settings; Norse Voice keeps only gain, and has no status for it
    // until the microphone connects again.
    let (ok, text) = call(&mcp, "get_kept_settings", json!({ "device": podmic }));
    assert!(ok, "{text}");
    assert!(text.contains("keeps no settings"), "{text}");
}

/// The NT-USB+ (D17.49, D17.50): on firmware 1.0.0 it is listed honestly and not controlled; on
/// 1.0.9 the settings written from Linux can be changed, and Norse Voice keeps them.
#[test]
fn an_nt_usb_plus_is_controlled_on_1_0_9_only_and_a_conflict_is_left_to_the_person() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(&dir, "nv-mcp-ntusbplus-test");
    let model = &nv_drivers::models::NT_USB_PLUS;
    let seen = svc.add_seen(nv_drivers::detect::Seen {
        port: "3-4".into(),
        vendor: 0x19F7,
        product: 0x0035,
        firmware: "1.0.0".into(),
        model: nv_drivers::models::by_usb(0x19F7, 0x0035),
    });
    let old = nv_sim::SimDevice::pretending_real(model).on_firmware("1.0.0");
    let old_h = old.handle();
    let old_id = svc.add_sim_as_hardware(old);
    let sim = nv_sim::SimDevice::pretending_real(model);
    let nt = sim.handle();
    nt.set("hpf.mode", Value::Choice(2));
    let id = svc.add_sim_as_hardware(sim);
    let served = Served::start(Arc::clone(&svc), dir);
    let mcp = served.mcp();

    let (ok, text) = call(&mcp, "list_devices", json!({}));
    assert!(ok, "{text}");
    let list: J = serde_json::from_str(&text).unwrap();
    let devices = list["devices"].as_array().unwrap();
    let real = devices.iter().find(|d| d["id"] == seen.as_str()).unwrap();
    assert_eq!(real["model"], "nt-usb-plus");
    assert_eq!(real["firmware"], "1.0.0");
    assert_eq!(real["controllable"], false);
    assert!(
        real["not_controllable_because"]
            .as_str()
            .is_some_and(|r| !r.is_empty()),
        "{real}"
    );
    let ours = devices.iter().find(|d| d["id"] == id.as_str()).unwrap();
    assert_eq!(ours["kept_settings"]["state"], "adopted", "{ours}");

    // Firmware 1.0.0: nothing, not even a question.
    let (ok, text) = call(
        &mcp,
        "set_setting",
        json!({ "device": old_id, "param": "hpf.mode", "value": "75 Hz" }),
    );
    assert!(!ok, "{text}");
    assert!(old_h.writes().is_empty());

    // 1.0.9: the high-pass filter, the switches and gain (through the sound card); not the
    // headphones.
    let (ok, text) = call(
        &mcp,
        "set_setting",
        json!({ "device": id, "param": "hpf.mode", "value": "75 Hz" }),
    );
    assert!(ok, "{text}");
    let (ok, text) = call(
        &mcp,
        "set_setting",
        json!({ "device": id, "param": "input.gain", "value": 11 }),
    );
    assert!(ok, "{text}");
    assert_eq!(nt.card().raw("Mic Capture Volume"), Some(vec![11]));
    let (ok, text) = call(
        &mcp,
        "set_setting",
        json!({ "device": id, "param": "headphone.level", "value": -13 }),
    );
    assert!(!ok, "headphone.level was written: {text}");
    assert_eq!(
        nt.writes(),
        [
            ("hpf.mode", Value::Choice(1)),
            ("input.gain", Value::Number(11.0))
        ]
    );

    // Unplugged; RØDE Central saves "Off" into the microphone; plugged in again.
    svc.remove_all();
    let sim = nv_sim::SimDevice::pretending_real(model);
    let nt = sim.handle();
    nt.set("hpf.mode", Value::Choice(0));
    let id = svc.add_sim_as_hardware(sim);
    assert!(nt.writes().is_empty(), "a conflict writes nothing");

    let (ok, text) = call(&mcp, "get_kept_settings", json!({ "device": id }));
    assert!(ok, "{text}");
    let kept: J = serde_json::from_str(&text).unwrap();
    assert_eq!(kept["kept_settings"]["state"], "conflict", "{kept}");
    let d = &kept["differences"][0];
    assert_eq!(d["setting"], "hpf.mode");
    assert_eq!(d["norse_voice"], "75 Hz");
    assert_eq!(d["on_microphone"], "Off");
    assert_eq!(kept["choices"].as_array().unwrap().len(), 2);
    assert!(kept["note"].as_str().unwrap().contains("Only the person"));
    // There is no tool to choose, and the raw request is refused for the assistant.
    assert!(
        !nv_mcp::tool_list()
            .iter()
            .any(|t| t.name.contains("resolve"))
    );
    let r = call_as_mcp(&served, &id).unwrap();
    let nv_ipc::Response::Error { message } = r else {
        panic!("the assistant resolved the conflict: {r:?}")
    };
    assert!(message.contains("Refused"), "{message}");
    assert!(nt.writes().is_empty());
}

/// Sends `resolve-settings` on a connection that says it is the MCP server.
fn call_as_mcp(served: &Served, id: &str) -> std::io::Result<nv_ipc::Response> {
    let mut c = nv_ipc::Client::connect_to(&served.socket, "mcp")?;
    c.call(&nv_ipc::Request::ResolveSettings {
        device: id.into(),
        choice: nv_ipc::KeptChoice::UseMine,
    })
}
