//! Voice effect MCP tools (D17.56, VX6) against the real service in a temporary environment.

use norse_rustguard::{GuardBuilder, LogConfig};
use nv_daemon::server::Listener;
use nv_daemon::service::Service;
use nv_daemon::studio::StudioConfig;
use nv_ipc::{Client, Request, Response, StudioCaller, StudioTransportState};
use nv_mcp::NorseVoiceMcp;
use rmcp::model::CallToolResult;
use serde_json::{Map, Value as J, json};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;

struct TestService {
    dir: PathBuf,
    socket: PathBuf,
    app_config: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestService {
    /// A service with voice effects switched on (D17.58).
    fn start() -> Self {
        Self::start_as(true)
    }

    fn start_as(voice_fx: bool) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-mcp-vxfx-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("profiles")).unwrap();
        fs::create_dir_all(dir.join("recordings")).unwrap();
        fs::create_dir_all(dir.join("voice-presets")).unwrap();
        fs::create_dir_all(dir.join("config/norse-voice")).unwrap();
        fs::write(
            dir.join("config/norse-voice/config.toml"),
            format!("[experimental]\nvoice_fx = {voice_fx}\n"),
        )
        .unwrap();
        let socket = dir.join("run/daemon.sock");
        let app_config = dir.join("config/norse-voice/app.toml");

        let guard = GuardBuilder::new("nv-mcp-vxfx-test")
            .log(LogConfig::off())
            .start_detached();
        let sentinel = nv_guard::Sentinel::new(guard);
        let store = nv_profile::Store::new(dir.join("profiles"));
        let service = Service::new(
            sentinel,
            Some(store),
            Some(dir.join("config/norse-voice/config.toml")),
        );
        service.configure_studio(StudioConfig {
            recordings_dir: Some(dir.join("recordings")),
            voice_presets_dir: Some(dir.join("voice-presets")),
            export_dirs_path: Some(dir.join("export-dirs.toml")),
            logind: nv_daemon::autopause::LogindTarget::Disabled,
        });
        service.add_simulated(&nv_drivers::models::PODMIC_USB);
        service.add_simulated(&nv_drivers::models::WIRELESS_MICRO);

        let listener = Listener::bind(&socket, false).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = Arc::clone(&stop);
            let svc = Arc::clone(&service);
            std::thread::spawn(move || {
                listener.serve(&svc, &stop);
                svc.stop_studio();
                svc.remove_all();
                drop(listener);
            })
        };
        Self {
            dir,
            socket,
            app_config,
            stop,
            thread: Some(thread),
        }
    }

    fn mcp(&self) -> NorseVoiceMcp {
        NorseVoiceMcp::with_app_config(Some(self.socket.clone()), Some(self.app_config.clone()))
    }

    fn app_client(&self) -> Client {
        Client::connect_to(&self.socket, "gui").unwrap()
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn args(v: J) -> Map<String, J> {
    match v {
        J::Object(m) => m,
        _ => panic!("arguments must be a JSON object"),
    }
}

fn call(mcp: &NorseVoiceMcp, tool: &str, a: J) -> (bool, String) {
    let r: CallToolResult = mcp.call_tool_blocking(tool, Some(&args(a)));
    let text = r
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    (r.is_error != Some(true), text)
}

fn ok_json(mcp: &NorseVoiceMcp, tool: &str, a: J) -> J {
    let (ok, text) = call(mcp, tool, a);
    assert!(ok, "{tool} failed: {text}");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{tool} returned non-JSON ({e}): {text}"))
}

fn refused(mcp: &NorseVoiceMcp, tool: &str, a: J) -> String {
    let (ok, text) = call(mcp, tool, a);
    assert!(!ok, "{tool} should have been refused, got: {text}");
    text
}

/// The id of a simulated channel to put effects on.
fn first_channel(mcp: &NorseVoiceMcp) -> String {
    let s = ok_json(mcp, "voice_fx_get", json!({}));
    s["channels"][0]["channel"].as_str().unwrap().to_owned()
}

fn start_recording(svc: &TestService) -> Client {
    let mut app = svc.app_client();
    match app
        .call(&Request::StudioStart {
            name: Some("FxLock".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap()
    {
        Response::StudioTransport { status } => {
            assert_eq!(status.state, StudioTransportState::Recording);
        }
        other => panic!("unexpected start response: {other:?}"),
    }
    app
}

/// Lets the person (the app client) allow or forbid live changes.
fn allow_live(app: &mut Client, on: bool) {
    let r = app
        .call(&Request::VoiceFxSettings {
            on_fault: None,
            allow_assistant_live: Some(on),
        })
        .unwrap();
    assert!(matches!(r, Response::VoiceFx { .. }), "{r:?}");
}

fn throttle_pause() {
    std::thread::sleep(std::time::Duration::from_millis(1100));
}

#[test]
fn get_and_list_read_the_state_and_say_what_the_limits_are() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let s = ok_json(&mcp, "voice_fx_get", json!({}));
    assert_eq!(s["available"], true);
    assert_eq!(s["allow_assistant_live"], false);
    assert!(!s["channels"].as_array().unwrap().is_empty());
    let note = s["note"].as_str().unwrap();
    assert!(
        note.contains("25 ms") && note.contains("voice_fx_off"),
        "{note}"
    );
    assert!(note.contains("Allow the assistant to change voice effects live"));
    assert!(
        refused(&mcp, "voice_fx_get", json!({ "channel": "nope" })).contains("No mixer channel")
    );

    let l = ok_json(&mcp, "voice_fx_list", json!({}));
    assert!(
        l["effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["builtin"] == true)
    );
    assert!(!l["params"].as_array().unwrap().is_empty());
    let p = &l["params"][0];
    for k in [
        "id", "key", "group", "unit", "min", "max", "step", "default",
    ] {
        assert!(p.get(k).is_some(), "{k} missing in {p}");
    }
    assert!(l["note"].as_str().unwrap().contains("not a privacy tool"));
}

#[test]
fn choosing_does_not_switch_on_and_on_true_does_with_one_undo_step() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let ch = first_channel(&mcp);
    let list = ok_json(&mcp, "voice_fx_list", json!({}));
    let effect = list["effects"][0]["id"].as_str().unwrap().to_owned();

    let chosen = ok_json(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "effect": effect }),
    );
    let c = &chosen["channels"][0];
    assert_eq!(c["effect"], effect.as_str());
    assert_eq!(c["on"], false, "choosing an effect must not switch it on");
    assert!(c["note"].as_str().unwrap().contains("on=true"));

    let on = ok_json(&mcp, "voice_fx_set", json!({ "channel": ch, "on": true }));
    assert_eq!(on["channels"][0]["on"], true);
    assert_eq!(on["undoable"], true);
    assert!(on["step_id"].is_u64());
    assert!(on["note"].as_str().unwrap().contains("mixer_undo"));
    assert!(on["channels"][0]["latency_ms"].as_f64().unwrap() > 0.0);

    // The step is the assistant's: mixer_undo takes it back.
    throttle_pause();
    ok_json(&mcp, "mixer_undo", json!({}));
    let s = ok_json(&mcp, "voice_fx_get", json!({ "channel": ch }));
    assert_eq!(s["channels"][0]["on"], false);
}

#[test]
fn off_always_works_during_recording_and_with_voice_mix_on() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let ch = first_channel(&mcp);
    let mut app = svc.app_client();
    // The person switches an effect on.
    let r = app
        .call(&Request::VoiceFxSet {
            channel: Some(ch.clone()),
            effect: Some("robot".into()),
            amount: None,
            params: Default::default(),
            on: Some(true),
            by: StudioCaller::User,
        })
        .unwrap();
    assert!(matches!(r, Response::VoiceFx { .. }), "{r:?}");
    let _rec = start_recording(&svc);
    app.call(&Request::VoiceMixSet { on: true }).unwrap();

    // Both locks are on, and off still works. It is not rate limited either.
    for _ in 0..8 {
        let off = ok_json(&mcp, "voice_fx_off", json!({ "channel": ch }));
        assert_eq!(off["channels"][0]["on"], false);
    }
    // Choosing "off" through voice_fx_set is the same thing and also not refused.
    ok_json(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "effect": "off" }),
    );
    ok_json(&mcp, "voice_fx_set", json!({ "on": false }));
}

#[test]
fn recording_blocks_switching_on_and_changing_and_explains_what_to_do() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let ch = first_channel(&mcp);
    let _rec = start_recording(&svc);
    let e = refused(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "effect": "robot", "on": true }),
    );
    assert!(
        e.contains("recording") && e.contains("voice_fx_off") && e.contains("stop the recording"),
        "{e}"
    );
    assert!(e.contains("Nothing was changed"), "{e}");
    throttle_pause();
    let e = refused(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "effect": "robot" }),
    );
    assert!(e.contains("recording"), "{e}");
    // The permission to change live does not lift the recording lock.
    let mut app = svc.app_client();
    allow_live(&mut app, true);
    throttle_pause();
    let e = refused(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "effect": "robot", "on": true }),
    );
    assert!(e.contains("recording"), "{e}");
    ok_json(&mcp, "voice_fx_off", json!({ "channel": ch }));
}

#[test]
fn voice_mix_lock_is_lifted_only_by_the_live_permission() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let ch = first_channel(&mcp);
    let mut app = svc.app_client();
    app.call(&Request::VoiceMixSet { on: true }).unwrap();

    let e = refused(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "effect": "robot", "on": true }),
    );
    assert!(
        e.contains("Norse Voice Mix")
            && e.contains("Allow the assistant to change voice effects live"),
        "{e}"
    );
    assert!(e.contains("Settings") && e.contains("voice_fx_off"), "{e}");
    let g = ok_json(&mcp, "voice_fx_get", json!({}));
    assert_eq!(g["allow_assistant_live"], false);

    allow_live(&mut app, true);
    throttle_pause();
    let on = ok_json(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "effect": "robot", "on": true }),
    );
    assert_eq!(on["channels"][0]["on"], true);
    assert_eq!(on["allow_assistant_live"], true);

    // The lock is back as soon as the person forbids it, and off still works.
    allow_live(&mut app, false);
    throttle_pause();
    refused(&mcp, "voice_fx_set", json!({ "channel": ch, "amount": 55 }));
    ok_json(&mcp, "voice_fx_off", json!({ "channel": ch }));

    // The permission only lifts the live lock: a recording still blocks.
    allow_live(&mut app, true);
    let _rec = start_recording(&svc);
    let e = refused(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "effect": "robot", "on": true }),
    );
    assert!(e.contains("recording"), "{e}");
}

#[test]
fn small_steps_apply_to_amount_and_values_of_a_chosen_effect() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let ch = first_channel(&mcp);
    ok_json(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "effect": "robot", "amount": 50 }),
    );
    throttle_pause();
    let e = refused(&mcp, "voice_fx_set", json!({ "channel": ch, "amount": 90 }));
    assert!(e.contains("at most 10") && e.contains("Try 60"), "{e}");
    throttle_pause();
    let s = ok_json(&mcp, "voice_fx_set", json!({ "channel": ch, "amount": 60 }));
    assert_eq!(s["channels"][0]["amount"], 60.0);
    throttle_pause();
    let e = refused(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "params": { "pitch": 12 } }),
    );
    assert!(e.contains("pitch") && e.contains("per call"), "{e}");
    // A fresh choice has no step limit.
    throttle_pause();
    ok_json(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "effect": "robot", "amount": 100 }),
    );
    // Bad arguments are explained.
    assert!(refused(&mcp, "voice_fx_set", json!({})).contains("at least one"));
    assert!(
        refused(&mcp, "voice_fx_set", json!({ "effect": "off", "on": true }))
            .contains("not \"off\"")
    );
    assert!(
        refused(
            &mcp,
            "voice_fx_set",
            json!({ "channel": ch, "amount": 101 })
        )
        .contains("between")
    );
}

#[test]
fn unknown_effect_is_explained_and_nothing_changes() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let e = refused(
        &mcp,
        "voice_fx_set",
        json!({ "effect": "no-such-effect", "on": true }),
    );
    assert!(e.contains("No voice effect called"), "{e}");
    let s = ok_json(&mcp, "voice_fx_get", json!({}));
    assert!(
        s["channels"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["on"] == false)
    );
}

#[test]
fn writes_share_the_rate_limit_but_off_does_not() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let ch = first_channel(&mcp);
    let mut hit = false;
    for i in 0..8 {
        let (ok, text) = call(
            &mcp,
            "voice_fx_set",
            json!({ "channel": ch, "effect": "robot", "amount": (i % 2) * 5 + 50 }),
        );
        if !ok {
            assert!(text.contains("at most 5 changes per second"), "{text}");
            hit = true;
            break;
        }
    }
    assert!(hit, "the sixth write in a second must be refused");
    ok_json(&mcp, "voice_fx_off", json!({ "channel": ch }));
    let e = refused(
        &mcp,
        "voice_fx_save_preset",
        json!({ "id": "mine", "name": "Mine", "channel": ch }),
    );
    assert!(e.contains("at most 5 changes per second"), "{e}");
}

#[test]
fn saving_works_never_overwrites_and_saved_effects_can_be_chosen() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let ch = first_channel(&mcp);
    ok_json(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "effect": "robot" }),
    );
    let saved = ok_json(
        &mcp,
        "voice_fx_save_preset",
        json!({ "id": "my-robot", "name": "My robot", "channel": ch }),
    );
    assert_eq!(saved["saved"]["id"], "my-robot");
    assert_eq!(saved["saved"]["builtin"], false);
    let list = ok_json(&mcp, "voice_fx_list", json!({}));
    assert!(
        list["effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["id"] == "my-robot")
    );

    let e = refused(
        &mcp,
        "voice_fx_save_preset",
        json!({ "id": "my-robot", "name": "Other", "channel": ch }),
    );
    assert!(
        e.contains("Replacing it needs the person") && e.contains("Nothing was changed"),
        "{e}"
    );
    assert!(
        refused(
            &mcp,
            "voice_fx_save_preset",
            json!({ "id": "robot", "name": "X", "channel": ch })
        )
        .contains("ready-made")
    );
    assert!(
        refused(
            &mcp,
            "voice_fx_save_preset",
            json!({ "id": "Bad Id", "name": "X", "channel": ch })
        )
        .contains("lower-case")
    );
    assert!(
        refused(
            &mcp,
            "voice_fx_save_preset",
            json!({ "id": "x", "name": "X" })
        )
        .contains("params, or a channel")
    );

    throttle_pause();
    let s = ok_json(
        &mcp,
        "voice_fx_set",
        json!({ "channel": ch, "effect": "my-robot" }),
    );
    assert_eq!(s["channels"][0]["custom"], "my-robot");
}

#[test]
fn there_is_no_tool_to_delete_change_settings_retry_or_grant_the_permission() {
    let names: Vec<String> = nv_mcp::tool_list()
        .iter()
        .map(|t| t.name.to_string())
        .collect();
    for n in names.iter().filter(|n| n.contains("voice_fx")) {
        for bad in ["delete", "settings", "retry", "allow", "live", "permission"] {
            assert!(!n.contains(bad), "{n}");
        }
    }
    // Even by hand, the service refuses what the assistant must not do.
    let svc = TestService::start();
    let mut mcp_client = Client::connect_to(&svc.socket, "mcp").unwrap();
    for (req, word) in [
        (Request::VoiceFxDelete { id: "x".into() }, "delete"),
        (
            Request::VoiceFxSettings {
                on_fault: None,
                allow_assistant_live: Some(true),
            },
            "settings",
        ),
        (Request::VoiceFxRetry, "safety breaker"),
    ] {
        match mcp_client.call(&req).unwrap() {
            Response::Error { message } => assert!(
                message.contains("Refused") && message.contains(word),
                "{message}"
            ),
            other => panic!("{other:?}"),
        }
    }
    let g = ok_json(&svc.mcp(), "voice_fx_get", json!({}));
    assert_eq!(g["allow_assistant_live"], false);
}

/// Hidden (D17.58): the assistant is not offered the tools, gets "no such tool" when it tries one,
/// and is not told about voice effects anywhere else in the list. The mix tools stay.
#[test]
fn switched_off_there_are_no_voice_effect_tools() {
    let names = |mcp: &NorseVoiceMcp| -> Vec<String> {
        nv_mcp::tool_list_for(mcp.experimental())
            .iter()
            .map(|t| t.name.to_string())
            .collect()
    };
    let fx = [
        "voice_fx_get",
        "voice_fx_list",
        "voice_fx_set",
        "voice_fx_off",
        "voice_fx_save_preset",
        "voice_fx_apply",
    ];
    let (on, off) = (TestService::start(), TestService::start_as(false));
    let all = names(&on.mcp());
    let some = names(&off.mcp());
    assert!(fx.iter().all(|n| all.iter().any(|a| a == n)), "{all:?}");
    let rest: Vec<String> = all
        .iter()
        .filter(|n| !fx.contains(&n.as_str()))
        .cloned()
        .collect();
    assert_eq!(some, rest, "only those tools are gone");
    assert!(some.iter().any(|n| n == "set_voice_mix"));
    for t in nv_mcp::tool_list_for(off.mcp().experimental()) {
        let text = serde_json::to_string(&t).unwrap().to_lowercase();
        for word in ["voice_fx", "voice-fx", "voice effect"] {
            assert!(!text.contains(word), "{}: {word}", t.name);
        }
    }
    let ch = "sim-podmic-usb";
    for (tool, a) in [
        ("voice_fx_get", json!({})),
        ("voice_fx_list", json!({})),
        (
            "voice_fx_set",
            json!({ "channel": ch, "effect": "robot", "on": true }),
        ),
        ("voice_fx_off", json!({})),
        ("voice_fx_apply", json!({ "take": "t", "effect": "robot" })),
    ] {
        let e = refused(&off.mcp(), tool, a);
        assert!(
            e.contains("There is no tool called") && !e.contains("voice_fx_save_preset"),
            "{e}"
        );
    }
    // No service at all: nothing is known to be on.
    let gone = NorseVoiceMcp::new(Some(off.dir.join("nowhere.sock")));
    assert_eq!(names(&gone), some);
}
