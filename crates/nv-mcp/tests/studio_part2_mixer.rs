//! Tests for Part 2 Studio Mixer and Voice Preset MCP tools (D17.6, D17.25, D17.29).
//!
//! Tests run against:
//! 1. The real `nv-daemon` `Service` in-process on a temporary Unix socket (PodMic USB D17.6
//!    lockout, Wireless Micro strip writes, small-step limits, presets, save collision refusal,
//!    A/B slot switching, `mixer_undo`, rate limiting, and recording lock + override).
//! 2. A mock IPC server on a temporary Unix socket (explicit `max_step_per_call` metadata
//!    override, unknown `NaN` parameter values, daemon-side error handling, and full
//!    `MixerChannelMeters` reporting).

use norse_rustguard::{GuardBuilder, LogConfig};
use nv_daemon::server::Listener;
use nv_daemon::service::Service;
use nv_daemon::studio::StudioConfig;
use nv_ipc::{
    Client, MixerChannelMeters, MixerChannelState, MixerGainReduction, MixerParam, MixerScale,
    MixerSlot, MixerStage, MixerState, MixerUnit, Request, Response, StudioCaller, StudioStatus,
    StudioTransportState, recv, send,
};
use nv_mcp::NorseVoiceMcp;
use rmcp::model::CallToolResult;
use serde_json::{Map, Value as J, json};
use std::fs;
use std::io::BufReader;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

struct TestService {
    dir: PathBuf,
    socket: PathBuf,
    app_config: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestService {
    fn start() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-mcp-mixer-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("profiles")).unwrap();
        fs::create_dir_all(dir.join("recordings")).unwrap();
        fs::create_dir_all(dir.join("voice-presets")).unwrap();
        let socket = dir.join("run/daemon.sock");
        let app_config = dir.join("config/norse-voice/app.toml");

        let guard = GuardBuilder::new("nv-mcp-mixer-test")
            .log(LogConfig::off())
            .start_detached();
        let sentinel = nv_guard::Sentinel::new(guard);
        let store = nv_profile::Store::new(dir.join("profiles"));
        let service = Service::new(sentinel, Some(store), None);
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

fn find_channel<'a>(state: &'a J, channel: &str) -> &'a J {
    state["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["channel"] == channel)
        .unwrap_or_else(|| panic!("missing channel {channel} in {state}"))
}

fn find_param<'a>(channel_obj: &'a J, id: &str) -> &'a J {
    channel_obj["params"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id)
        .unwrap_or_else(|| panic!("missing param {id} in {channel_obj}"))
}

#[test]
fn mixer_get_shows_metadata_podmic_lockout_and_step_limits() {
    let svc = TestService::start();
    let mcp = svc.mcp();

    let state = ok_json(&mcp, "mixer_get", json!({}));
    // A receiver starts in Merged; a microphone with a cable never is.
    assert_eq!(
        find_channel(&state, "sim-wireless-micro")["one_voice"],
        true
    );
    assert_eq!(find_channel(&state, "sim-podmic-usb")["one_voice"], false);
    assert_eq!(state["allow_agent_during_recording"], false);
    assert_eq!(state["can_undo"], false);
    assert_eq!(state["can_redo"], false);

    // D17.6: PodMic USB disables software strip processing and marks all strip params non-writable.
    let pod = find_channel(&state, "sim-podmic-usb");
    assert_eq!(pod["software_processing_allowed"], false);
    assert_eq!(pod["slot"], "a");
    for p in pod["params"].as_array().unwrap() {
        assert_eq!(
            p["writable"], false,
            "PodMic param should not be writable: {p}"
        );
    }

    // Wireless Micro allows software strip processing with nv-dsp metadata & computed max_step_per_call.
    let wm = find_channel(&state, "sim-wireless-micro");
    assert_eq!(wm["software_processing_allowed"], true);
    let trim = find_param(wm, "trim.gain");
    assert_eq!(trim["min"], -24.0);
    assert_eq!(trim["max"], 24.0);
    assert_eq!(trim["step"], 0.5);
    assert_eq!(trim["unit"], "db");
    assert_eq!(trim["scale"], "linear");
    assert_eq!(trim["writable"], true);
    assert_eq!(trim["max_step_per_call"], 6.0);

    let hpf_freq = find_param(wm, "high-pass.freq");
    assert_eq!(hpf_freq["unit"], "hz");
    assert_eq!(hpf_freq["scale"], "log");
    assert_eq!(hpf_freq["max_step_per_call"], 16.0);

    let eq_on = find_param(wm, "voice-eq.enabled");
    assert_eq!(eq_on["unit"], "switch");
    assert_eq!(eq_on["max_step_per_call"], J::Null);

    // Mix limiter parameters live under mix_params and are writable.
    let ceiling = state["mix_params"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "mix-limiter.ceiling")
        .unwrap();
    assert_eq!(ceiling["writable"], true);
    assert_eq!(ceiling["unit"], "dbfs");
    assert_eq!(ceiling["max_step_per_call"], 6.0);
}

#[test]
fn mixer_set_and_block_enforce_steps_podmic_lockout_and_undo() {
    let svc = TestService::start();
    let mcp = svc.mcp();

    // PodMic USB software strip writes are refused per D17.6.
    let err = refused(
        &mcp,
        "mixer_set",
        json!({ "channel": "sim-podmic-usb", "block": "voice-eq", "param": "presence", "value": 2.0 }),
    );
    assert!(err.contains("D17.6") && err.contains("PodMic"), "{err}");

    let err = refused(
        &mcp,
        "mixer_block",
        json!({ "channel": "sim-podmic-usb", "block": "compressor", "on": true }),
    );
    assert!(err.contains("D17.6") && err.contains("PodMic"), "{err}");

    // Mix limiter works even when PodMic USB is present.
    let mix_res = ok_json(
        &mcp,
        "mixer_set",
        json!({ "channel": "mix", "param": "mix-limiter.ceiling", "value": "-2.5 dBFS" }),
    );
    assert_eq!(mix_res["channel"], "mix");
    assert_eq!(mix_res["param"], "mix-limiter.ceiling");
    assert_eq!(mix_res["value"], -2.5);
    assert_eq!(mix_res["undoable"], true);

    // Wireless Micro step limits: +6 dB allowed, +7 dB refused.
    let err = refused(
        &mcp,
        "mixer_set",
        json!({ "channel": "sim-wireless-micro", "param": "trim.gain", "value": 7.0 }),
    );
    assert!(err.contains("at most 6 dB"), "{err}");

    let trim_res = ok_json(
        &mcp,
        "mixer_set",
        json!({ "channel": "sim-wireless-micro", "block": "trim", "param": "gain", "value": "5.5 dB" }),
    );
    assert_eq!(trim_res["value"], 5.5);
    assert_eq!(trim_res["was"], 0.0);

    // Non-dB parameter enforces 10% of range (high-pass.freq: 40..200 -> max step 16 Hz).
    let err = refused(
        &mcp,
        "mixer_set",
        json!({ "channel": "sim-wireless-micro", "block": "high-pass", "param": "freq", "value": 100.0 }),
    );
    assert!(err.contains("at most 16 Hz"), "{err}");

    let hpf_res = ok_json(
        &mcp,
        "mixer_set",
        json!({ "channel": "sim-wireless-micro", "block": "high-pass", "param": "freq", "value": 96.0 }),
    );
    assert_eq!(hpf_res["value"], 96.0);

    // Toggle DSP blocks (including "denoise" alias for "noise-reduction") as 1 undo step.
    let blk = ok_json(
        &mcp,
        "mixer_block",
        json!({ "channel": "sim-wireless-micro", "block": "denoise", "on": true }),
    );
    assert_eq!(blk["enabled"], true);
    assert_eq!(blk["param"], "noise-reduction.enabled");
    assert_eq!(blk["undoable"], true);

    // Disabling trim is refused cleanly.
    let err = refused(
        &mcp,
        "mixer_block",
        json!({ "channel": "sim-wireless-micro", "block": "trim", "on": false }),
    );
    assert!(err.contains("Trim"), "{err}");

    // Undo restores denoise back to off.
    let undone = ok_json(&mcp, "mixer_undo", json!({}));
    let wm = find_channel(&undone, "sim-wireless-micro");
    assert_eq!(find_param(wm, "noise-reduction.enabled")["value"], 0.0);

    // Wait for write window, then test User-vs-Agent undo boundary.
    std::thread::sleep(Duration::from_millis(1050));

    let mut app = svc.app_client();
    let user_resp = app
        .call(&Request::StudioMixerSet {
            channel: "sim-wireless-micro".into(),
            param: "voice-eq.presence".into(),
            value: 3.0,
            by: StudioCaller::User,
        })
        .unwrap();
    assert!(matches!(user_resp, Response::StudioMixerParamSet { .. }));

    // Agent undo must refuse when the person's change is at the top of the undo stack.
    let err = refused(&mcp, "mixer_undo", json!({}));
    assert!(err.contains("person"), "{err}");
}

#[test]
fn voice_presets_list_apply_save_collision_and_ab_switch() {
    let svc = TestService::start();
    let mcp = svc.mcp();

    let list = ok_json(&mcp, "list_voice_presets", json!({}));
    let presets = list["presets"].as_array().unwrap();
    let yt = presets
        .iter()
        .find(|p| p["id"] == "youtube-narration")
        .expect("youtube-narration built-in preset must exist");
    assert_eq!(yt["built_in"], true);
    assert!(!yt["description"].as_str().unwrap().is_empty());
    assert!(!yt["values"].as_array().unwrap().is_empty());
    assert!(yt["loudness_target"].is_object());

    // PodMic USB cannot receive software voice presets (D17.6).
    let err = refused(
        &mcp,
        "mixer_preset",
        json!({ "channel": "sim-podmic-usb", "name": "youtube-narration" }),
    );
    assert!(err.contains("D17.6") && err.contains("PodMic"), "{err}");

    // Apply preset on Wireless Micro without step limit; updates preset & latency_ms & can_undo.
    let applied = ok_json(
        &mcp,
        "mixer_preset",
        json!({ "channel": "sim-wireless-micro", "name": "youtube-narration" }),
    );
    let wm = find_channel(&applied, "sim-wireless-micro");
    assert_eq!(wm["preset"], "youtube-narration");
    assert!(wm["latency_ms"].as_f64().unwrap() > 0.0);
    assert_eq!(applied["can_undo"], true);

    // Save current strip as a brand-new user voice preset.
    let saved = ok_json(
        &mcp,
        "save_voice_preset",
        json!({ "channel": "sim-wireless-micro", "name": "Warm Studio" }),
    );
    assert_eq!(saved["name"], "Warm Studio");
    assert_eq!(saved["built_in"], false);

    // Colliding with existing user preset (case/space variant) or built-in preset MUST refuse.
    for collision in [
        "warm studio ",
        "Warm Studio",
        "YouTube narration",
        "youtube-narration",
    ] {
        let err = refused(
            &mcp,
            "save_voice_preset",
            json!({ "channel": "sim-wireless-micro", "name": collision }),
        );
        assert!(
            err.contains(
                "Overwriting a voice preset needs the person to confirm it in Norse Voice"
            ),
            "expected overwrite refusal for {collision:?}, got: {err}"
        );
    }

    // A/B slot switch and undo.
    let ab = ok_json(
        &mcp,
        "mixer_ab",
        json!({ "channel": "sim-wireless-micro", "slot": "b" }),
    );
    assert_eq!(ab["slot"], "b");
    assert_eq!(ab["undoable"], true);
    assert_eq!(
        find_channel(&ok_json(&mcp, "mixer_get", json!({})), "sim-wireless-micro")["slot"],
        "b"
    );

    let undone = ok_json(&mcp, "mixer_undo", json!({}));
    assert_eq!(find_channel(&undone, "sim-wireless-micro")["slot"], "a");

    // F12: a saved preset cannot carry the assistant past the step limit (D6, D17.18). Saving
    // +24 dB of trim is fine; applying it is not, in nv-mcp and in the service.
    std::thread::sleep(Duration::from_millis(1050));
    let trim_now = || {
        find_param(
            find_channel(&ok_json(&mcp, "mixer_get", json!({})), "sim-wireless-micro"),
            "trim.gain",
        )["value"]
            .as_f64()
            .unwrap()
    };
    let trim_before = trim_now();
    ok_json(
        &mcp,
        "save_voice_preset",
        json!({ "name": "Hot trim", "values": [{ "param": "trim.gain", "value": 24.0 }] }),
    );
    let err = refused(
        &mcp,
        "mixer_preset",
        json!({ "channel": "sim-wireless-micro", "name": "Hot trim" }),
    );
    assert!(
        err.contains("at most") && err.contains("trim.gain") && err.contains("Norse Voice"),
        "{err}"
    );
    assert_eq!(trim_now(), trim_before);
    // The service holds the line too, for any client that says it is the assistant.
    let mut app = svc.app_client();
    match app
        .call(&Request::StudioApplyVoicePreset {
            channel: "sim-wireless-micro".into(),
            preset: "Hot trim".into(),
            by: StudioCaller::Agent,
        })
        .unwrap()
    {
        Response::Error { message } => {
            assert!(message.contains("at most"), "{message}");
            assert!(message.contains("Apply it in the app"), "{message}");
        }
        other => panic!("the service applied a +24 dB jump for the assistant: {other:?}"),
    }
    assert_eq!(trim_now(), trim_before);
    // A saved preset close to the strip applies, and the person can apply any saved preset.
    let applied = ok_json(
        &mcp,
        "mixer_preset",
        json!({ "channel": "sim-wireless-micro", "name": "Warm Studio" }),
    );
    let preset = find_channel(&applied, "sim-wireless-micro")["preset"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(preset.contains("warm"), "{preset}");
    assert!(matches!(
        app.call(&Request::StudioApplyVoicePreset {
            channel: "sim-wireless-micro".into(),
            preset: "Hot trim".into(),
            by: StudioCaller::User,
        })
        .unwrap(),
        Response::StudioMixerState { .. }
    ));
    assert_eq!(trim_now(), 24.0);
}

#[test]
fn recording_lock_blocks_agent_mixer_writes_by_default_and_allows_when_enabled() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let mut app = svc.app_client();

    // Start recording directly as the User.
    let started = app
        .call(&Request::StudioStart {
            name: Some("MixerLockTest".into()),
            sources: vec!["sim-wireless-micro".into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap();
    match started {
        Response::StudioTransport { status } => {
            assert_eq!(status.state, StudioTransportState::Recording);
        }
        other => panic!("unexpected start response: {other:?}"),
    }

    // Read-only mixer calls remain allowed during recording.
    let state = ok_json(&mcp, "mixer_get", json!({}));
    assert_eq!(state["allow_agent_during_recording"], false);
    let meters = ok_json(&mcp, "mixer_meters", json!({ "seconds": 1 }));
    assert!(!meters["channels"].as_array().unwrap().is_empty());

    // All mixer writes are refused while recording when the setting is off (D17.29).
    let err = refused(
        &mcp,
        "mixer_set",
        json!({ "channel": "sim-wireless-micro", "param": "trim.gain", "value": 2.0 }),
    );
    assert!(err.contains("during active recording"), "{err}");

    assert!(
        refused(
            &mcp,
            "mixer_block",
            json!({ "channel": "sim-wireless-micro", "block": "gate", "on": true }),
        )
        .contains("during active recording")
    );
    assert!(
        refused(
            &mcp,
            "mixer_preset",
            json!({ "channel": "sim-wireless-micro", "name": "podcast-host" }),
        )
        .contains("during active recording")
    );
    assert!(
        refused(
            &mcp,
            "mixer_ab",
            json!({ "channel": "sim-wireless-micro", "slot": "b" }),
        )
        .contains("during active recording")
    );

    // Paused recording MUST also block mixer writes when allow_agent_during_recording is false,
    // without wasting rate-limit tokens!
    let paused = app
        .call(&Request::StudioPause {
            by: StudioCaller::User,
            reason: None,
        })
        .unwrap();
    assert!(matches!(paused, Response::StudioTransport { .. }));
    for _ in 0..6 {
        let err = refused(
            &mcp,
            "mixer_set",
            json!({ "channel": "sim-wireless-micro", "param": "trim.gain", "value": 1.0 }),
        );
        assert!(
            err.contains("Allow assistant mixer adjustments during recording"),
            "{err}"
        );
    }

    // Resume before enabling the override.
    let resumed = app
        .call(&Request::StudioResume {
            mode: nv_ipc::ResumeMode::Here,
            pick_up_from: None,
            preroll_secs: 0.0,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap();
    assert!(matches!(resumed, Response::StudioTransport { .. }));

    // Enable "Allow assistant mixer adjustments during recording" in settings.
    let updated = app
        .call(&Request::StudioSetAgentMixerInRecording { allow: true })
        .unwrap();
    assert!(matches!(updated, Response::StudioMixerState { .. }));

    // Now mixer writes and undo work during recording.
    let set_ok = ok_json(
        &mcp,
        "mixer_set",
        json!({ "channel": "sim-wireless-micro", "param": "trim.gain", "value": 2.0 }),
    );
    assert_eq!(set_ok["value"], 2.0);
    let blk_ok = ok_json(
        &mcp,
        "mixer_block",
        json!({ "channel": "sim-wireless-micro", "block": "gate", "on": true }),
    );
    assert_eq!(blk_ok["enabled"], true);
    let ab_ok = ok_json(
        &mcp,
        "mixer_ab",
        json!({ "channel": "sim-wireless-micro", "slot": "b" }),
    );
    assert_eq!(ab_ok["slot"], "b");
    let undo_ok = ok_json(&mcp, "mixer_undo", json!({}));
    assert_eq!(find_channel(&undo_ok, "sim-wireless-micro")["slot"], "a");

    let stopped = app
        .call(&Request::StudioStop {
            by: StudioCaller::User,
        })
        .unwrap();
    assert!(matches!(stopped, Response::StudioTransport { .. }));
}

#[test]
fn mixer_write_rate_limit_enforces_five_per_second() {
    let svc = TestService::start();
    let mcp = svc.mcp();

    for (i, slot) in ["b", "a", "b", "a", "b"].into_iter().enumerate() {
        let res = ok_json(
            &mcp,
            "mixer_ab",
            json!({ "channel": "sim-wireless-micro", "slot": slot }),
        );
        assert_eq!(res["slot"], slot, "write #{i}");
    }
    let err = refused(
        &mcp,
        "mixer_ab",
        json!({ "channel": "sim-wireless-micro", "slot": "a" }),
    );
    assert!(err.contains("at most 5 changes per second"), "{err}");

    // Rejected mixer_preset (unknown preset) and mixer_undo (empty stack) do not waste write tokens.
    let fresh_svc = TestService::start();
    let fresh = fresh_svc.mcp();
    assert!(refused(&fresh, "mixer_undo", json!({})).contains("Nothing to undo"));
    assert!(
        refused(
            &fresh,
            "mixer_preset",
            json!({ "channel": "sim-wireless-micro", "name": "nonexistent-preset" }),
        )
        .contains("No voice preset")
    );
    for (i, slot) in ["b", "a", "b", "a", "b"].into_iter().enumerate() {
        let res = ok_json(
            &fresh,
            "mixer_ab",
            json!({ "channel": "sim-wireless-micro", "slot": slot }),
        );
        assert_eq!(res["slot"], slot, "fresh write #{i}");
    }
}

struct MockMixerDaemon {
    dir: PathBuf,
    socket: PathBuf,
    handle: Option<JoinHandle<()>>,
}

impl MockMixerDaemon {
    fn start() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-mcp-mock-mixer-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        let state = MixerState {
            channels: vec![MixerChannelState {
                one_voice: false,
                channel: "pw:mock-mic".into(),
                label: "Mock Mic".into(),
                slot: MixerSlot::A,
                preset: None,
                preset_edited: false,
                fader_db: 0.0,
                pan: 0.0,
                mute: false,
                solo: false,
                software_processing_allowed: true,
                latency_ms: 20.0,
                compare: false,
                listen_stage: None,
                params: vec![
                    MixerParam {
                        id: "trim.gain".into(),
                        stage: MixerStage::Trim,
                        key: "gain".into(),
                        label: "Trim".into(),
                        unit: MixerUnit::Db,
                        min: -24.0,
                        max: 24.0,
                        step: 0.5,
                        default: 0.0,
                        scale: MixerScale::Linear,
                        stepped: false,
                        simple: true,
                        value: 0.0,
                        writable: true,
                        max_step_per_call: Some(2.0),
                    },
                    MixerParam {
                        id: "voice-eq.presence".into(),
                        stage: MixerStage::VoiceEq,
                        key: "presence".into(),
                        label: "Presence".into(),
                        unit: MixerUnit::Db,
                        min: -6.0,
                        max: 6.0,
                        step: 0.5,
                        default: 0.0,
                        scale: MixerScale::Linear,
                        stepped: false,
                        simple: true,
                        value: 0.0,
                        writable: false,
                        max_step_per_call: None,
                    },
                    MixerParam {
                        id: "gate.threshold".into(),
                        stage: MixerStage::Gate,
                        key: "threshold".into(),
                        label: "Threshold".into(),
                        unit: MixerUnit::Dbfs,
                        min: -80.0,
                        max: -20.0,
                        step: 1.0,
                        default: -50.0,
                        scale: MixerScale::Linear,
                        stepped: false,
                        simple: false,
                        value: -50.0,
                        writable: true,
                        max_step_per_call: Some(4.0),
                    },
                ],
            }],
            mix_params: vec![],
            mix_fader_db: 0.0,
            allow_agent_during_recording: false,
            can_undo: false,
            can_redo: false,
            cpu_pct: None,
        };

        let handle = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut w = stream.try_clone().unwrap();
                let mut r = BufReader::new(stream);
                let Ok(Some(hello)) = recv::<Request>(&mut r) else {
                    continue;
                };
                match hello {
                    Request::Hello { version, .. } => {
                        let _ = send(
                            &mut w,
                            &Response::Hello {
                                version,
                                experimental: Default::default(),
                            },
                        );
                    }
                    _ => continue,
                }
                while let Ok(Some(req)) = recv::<Request>(&mut r) {
                    match req {
                        Request::StudioMixerGet => {
                            let _ = send(
                                &mut w,
                                &Response::StudioMixerState {
                                    state: state.clone(),
                                },
                            );
                        }
                        Request::StudioStatus => {
                            let _ = send(
                                &mut w,
                                &Response::StudioStatus {
                                    status: StudioStatus {
                                        state: StudioTransportState::Idle,
                                        ..StudioStatus::default()
                                    },
                                },
                            );
                        }
                        Request::StudioMixerMeters { .. } => {
                            let _ = send(
                                &mut w,
                                &Response::StudioMixerMeters {
                                    channels: vec![
                                        MixerChannelMeters {
                                            channel: "pw:mock-mic".into(),
                                            peak_db: -6.5,
                                            rms_db: -18.2,
                                            lufs_m: Some(-17.8),
                                            lufs_s: Some(-18.1),
                                            lufs_i: Some(-18.4),
                                            noise_floor_db: Some(-62.0),
                                            voice_activity_pct: Some(74.5),
                                            reduction: MixerGainReduction {
                                                pop_guard_db: -1.5,
                                                gate_db: -4.0,
                                                compressor_db: -3.2,
                                                de_esser_db: -2.1,
                                                mix_limiter_db: 0.0,
                                            },
                                        },
                                        MixerChannelMeters {
                                            channel: "mix".into(),
                                            peak_db: -1.0,
                                            rms_db: -15.0,
                                            lufs_m: Some(-14.5),
                                            lufs_s: Some(-15.5),
                                            lufs_i: Some(-16.0),
                                            noise_floor_db: None,
                                            voice_activity_pct: None,
                                            reduction: MixerGainReduction {
                                                mix_limiter_db: -2.5,
                                                ..MixerGainReduction::default()
                                            },
                                        },
                                    ],
                                },
                            );
                        }
                        Request::StudioMixerSet { param, .. } if param == "gate.threshold" => {
                            let _ = send(
                                &mut w,
                                &Response::Error {
                                    message: "Daemon rejected gate threshold change for test."
                                        .into(),
                                },
                            );
                        }
                        Request::StudioMixerSet {
                            channel,
                            param,
                            value,
                            ..
                        } => {
                            let _ = send(
                                &mut w,
                                &Response::StudioMixerParamSet {
                                    channel,
                                    param,
                                    value,
                                    step_id: Some(1),
                                },
                            );
                        }
                        other => {
                            let _ = send(
                                &mut w,
                                &Response::Error {
                                    message: format!("unexpected mock request: {other:?}"),
                                },
                            );
                        }
                    }
                }
            }
        });

        Self {
            dir,
            socket,
            handle: Some(handle),
        }
    }
}

impl Drop for MockMixerDaemon {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
        if let Some(h) = self.handle.take() {
            drop(h);
        }
    }
}

#[test]
fn mock_daemon_checks_explicit_max_step_unknown_value_meters_and_daemon_rejection() {
    let mock = MockMixerDaemon::start();
    let mcp = NorseVoiceMcp::new(Some(mock.socket.clone()));

    // Explicit max_step_per_call = 2.0 from daemon metadata is exposed and enforced.
    let state = ok_json(&mcp, "mixer_get", json!({}));
    let ch = find_channel(&state, "pw:mock-mic");
    assert_eq!(find_param(ch, "trim.gain")["max_step_per_call"], 2.0);

    let err = refused(
        &mcp,
        "mixer_set",
        json!({ "channel": "pw:mock-mic", "param": "trim.gain", "value": 3.0 }),
    );
    assert!(err.contains("at most 2 dB"), "{err}");

    let ok = ok_json(
        &mcp,
        "mixer_set",
        json!({ "channel": "pw:mock-mic", "param": "trim.gain", "value": 2.0 }),
    );
    assert_eq!(ok["value"], 2.0);

    // Non-writable parameter in metadata is refused cleanly.
    let err = refused(
        &mcp,
        "mixer_set",
        json!({ "channel": "pw:mock-mic", "param": "voice-eq.presence", "value": 1.0 }),
    );
    assert!(err.contains("not writable"), "{err}");

    // Daemon-side rejection is surfaced cleanly without panic.
    let err = refused(
        &mcp,
        "mixer_set",
        json!({ "channel": "pw:mock-mic", "param": "gate.threshold", "value": -48.0 }),
    );
    assert!(err.contains("Daemon rejected gate threshold"), "{err}");

    // mixer_meters surfaces peak, rms, LUFS (M/S/I), noise_floor_db, voice_activity_pct, and block reduction.
    // F6: `seconds` sums up a window the service keeps; the note says how, and that the first
    // answer has only the latest values.
    let meters = ok_json(&mcp, "mixer_meters", json!({ "seconds": 5 }));
    let note = meters["note"].as_str().unwrap();
    assert!(note.contains("over the last 5 s"), "{note}");
    assert!(
        note.contains("first answer has only the latest values"),
        "{note}"
    );
    // A mix entry with lufs_i is the engine's measurement of Mix.wav, not an estimate.
    assert!(note.contains("measured by the audio engine"), "{note}");
    assert!(!note.contains("estimate from"), "{note}");
    let mix = &meters["channels"][1];
    assert_eq!(mix["channel"], "mix");
    assert_eq!(mix["estimated"], false);
    assert_eq!(mix["lufs_i"], -16.0);
    assert_eq!(mix["reduction"]["mix_limiter_db"], -2.5);
    assert!(
        meters["channels"][0]["reduction"]
            .get("mix_limiter_db")
            .is_none()
    );
    let m = &meters["channels"][0];
    assert_eq!(m["estimated"], false);
    assert_eq!(m["channel"], "pw:mock-mic");
    assert_eq!(m["peak_db"], -6.5);
    assert_eq!(m["rms_db"], -18.2);
    assert_eq!(m["lufs_m"], -17.8);
    assert_eq!(m["lufs_s"], -18.1);
    assert_eq!(m["lufs_i"], -18.4);
    assert_eq!(m["noise_floor_db"], -62.0);
    assert_eq!(m["voice_activity_pct"], 74.5);
    assert_eq!(m["reduction"]["pop_guard_db"], -1.5);
    assert_eq!(m["reduction"]["gate_db"], -4.0);
    assert_eq!(m["reduction"]["compressor_db"], -3.2);
    assert_eq!(m["reduction"]["de_esser_db"], -2.1);

    // Out-of-range seconds argument is rejected cleanly.
    assert!(refused(&mcp, "mixer_meters", json!({ "seconds": 31 })).contains("between 1 and 30"));
}

#[test]
fn mixer_set_many_copy_ab_and_save_preset_values_and_no_compare_listen() {
    // Compare and Listen must NEVER be exposed to agents as MCP tools.
    let tool_names: Vec<String> = nv_mcp::tool_list()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    assert!(
        !tool_names
            .iter()
            .any(|n| n.contains("compare") || n.contains("listen")),
        "Compare/Listen must not be exposed as MCP tools: {tool_names:?}"
    );

    let svc = TestService::start();
    let mcp = svc.mcp();
    let wm = "sim-wireless-micro";
    let pm = "sim-podmic-usb";

    // PodMic USB D17.6 refuses mixer_set_many and mixer_copy_ab without consuming write tokens.
    assert!(
        refused(
            &mcp,
            "mixer_set_many",
            json!({
                "channel": pm,
                "params": [{ "param": "voice-eq.presence", "value": 1.0 }]
            })
        )
        .contains("PodMic USB")
    );
    assert!(
        refused(&mcp, "mixer_copy_ab", json!({ "channel": pm, "from": "a" }))
            .contains("PodMic USB")
    );

    // Atomic pre-validation on mixer_set_many: if 2nd param exceeds step limit, 1st param is untouched.
    let initial = ok_json(&mcp, "mixer_get", json!({}));
    let wm_ch0 = find_channel(&initial, wm);
    let orig_trim = find_param(wm_ch0, "trim.gain")["value"].as_f64().unwrap();
    let orig_pres = find_param(wm_ch0, "voice-eq.presence")["value"]
        .as_f64()
        .unwrap();
    let err_step = refused(
        &mcp,
        "mixer_set_many",
        json!({
            "channel": wm,
            "params": [
                { "block": "voice-eq", "param": "presence", "value": 2.0 },
                { "param": "trim.gain", "value": 10.0 }
            ]
        }),
    );
    assert!(err_step.contains("at most 6 dB"), "{err_step}");
    let unchanged = ok_json(&mcp, "mixer_get", json!({}));
    assert_eq!(
        find_param(find_channel(&unchanged, wm), "voice-eq.presence")["value"],
        orig_pres
    );
    assert_eq!(
        find_param(find_channel(&unchanged, wm), "trim.gain")["value"],
        orig_trim
    );

    // Valid mixer_set_many applies multiple params as ONE undoable step (5 write tokens still intact).
    let batch = ok_json(
        &mcp,
        "mixer_set_many",
        json!({
            "channel": wm,
            "params": [
                { "block": "voice-eq", "param": "presence", "value": 2.5 },
                { "param": "trim.gain", "value": 3.0 },
                { "block": "body", "param": "amount", "value": 25.0 }
            ]
        }),
    );
    assert_eq!(batch["applied_count"], 3);
    assert_eq!(batch["undoable"], true);
    assert_eq!(batch["can_undo"], true);
    let wm_after = find_channel(&batch, wm);
    assert_eq!(find_param(wm_after, "voice-eq.presence")["value"], 2.5);
    assert_eq!(find_param(wm_after, "trim.gain")["value"], 3.0);
    assert_eq!(find_param(wm_after, "body.amount")["value"], 25.0);

    // ONE mixer_undo reverts all 3 params together.
    let undone = ok_json(&mcp, "mixer_undo", json!({}));
    assert_eq!(undone["can_undo"], false);
    let wm_undone = find_channel(&undone, wm);
    assert_eq!(
        find_param(wm_undone, "voice-eq.presence")["value"],
        orig_pres
    );
    assert_eq!(find_param(wm_undone, "trim.gain")["value"], orig_trim);

    // Re-apply a change on slot A, copy A -> B with mixer_copy_ab, switch to B to verify, then undo.
    ok_json(
        &mcp,
        "mixer_set_many",
        json!({
            "channel": wm,
            "label": "Warm presence",
            "params": [{ "param": "voice-eq.presence", "value": 2.0 }]
        }),
    );
    let copied = ok_json(&mcp, "mixer_copy_ab", json!({ "channel": wm, "from": "a" }));
    assert_eq!(copied["from"], "a");
    assert_eq!(copied["to"], "b");
    assert_eq!(copied["undoable"], true);

    ok_json(&mcp, "mixer_ab", json!({ "channel": wm, "slot": "b" }));
    let slot_b = ok_json(&mcp, "mixer_get", json!({}));
    assert_eq!(find_channel(&slot_b, wm)["slot"], "b");
    assert_eq!(
        find_param(find_channel(&slot_b, wm), "voice-eq.presence")["value"],
        2.0
    );
    // Undo slot switch and copy A->B.
    std::thread::sleep(Duration::from_millis(1050));
    ok_json(&mcp, "mixer_undo", json!({}));
    let after_undo_copy = ok_json(&mcp, "mixer_undo", json!({}));
    assert_eq!(after_undo_copy["can_undo"], true);

    // save_voice_preset with explicit values (without channel), create_only enforced.
    assert!(
        refused(&mcp, "save_voice_preset", json!({ "name": "MissingBoth" }))
            .contains("at least one")
    );
    assert!(
        refused(
            &mcp,
            "save_voice_preset",
            json!({
                "name": "BadMixLimiter",
                "values": [{ "param": "mix-limiter.ceiling", "value": -2.0 }]
            })
        )
        .contains("Mix limiter")
    );

    std::thread::sleep(Duration::from_millis(1050));
    let saved = ok_json(
        &mcp,
        "save_voice_preset",
        json!({
            "name": "Explicit Crispy",
            "values": [
                { "block": "voice-eq", "param": "enabled", "value": true },
                { "param": "voice-eq.presence", "value": "3 dB" },
                { "param": "high-pass.enabled", "value": true },
                { "param": "high-pass.freq", "value": 90 }
            ]
        }),
    );
    assert_eq!(saved["name"], "Explicit Crispy");
    assert_eq!(saved["built_in"], false);
    assert!(saved["channel"].is_null());

    // Duplicate name is refused (create_only: true).
    assert!(
        refused(
            &mcp,
            "save_voice_preset",
            json!({
                "name": "explicit crispy",
                "values": [{ "param": "voice-eq.presence", "value": 1.0 }]
            })
        )
        .contains("Overwriting a voice preset")
    );

    // Apply the newly saved explicit preset to Wireless Micro.
    let applied = ok_json(
        &mcp,
        "mixer_preset",
        json!({ "channel": wm, "name": "Explicit Crispy" }),
    );
    assert_eq!(
        find_param(find_channel(&applied, wm), "voice-eq.presence")["value"],
        3.0
    );

    // Recording lock blocks mixer_set_many and mixer_copy_ab.
    let mut app = svc.app_client();
    let started = app
        .call(&Request::StudioStart {
            name: Some("MixerA5Lock".into()),
            sources: vec![wm.into()],
            count_in_secs: None,
            by: StudioCaller::User,
            confirm_token: None,
        })
        .unwrap();
    assert!(matches!(started, Response::StudioTransport { .. }));

    assert!(
        refused(
            &mcp,
            "mixer_set_many",
            json!({
                "channel": wm,
                "params": [{ "param": "trim.gain", "value": 1.0 }]
            })
        )
        .contains("active recording")
    );
    assert!(
        refused(&mcp, "mixer_copy_ab", json!({ "channel": wm, "from": "a" }))
            .contains("active recording")
    );

    app.call(&Request::StudioStop {
        by: StudioCaller::User,
    })
    .unwrap();
}

/// The faders reach the mixer in safe steps, and a receiver in Split has a channel for each
/// transmitter, which start as the merged one was.
#[test]
fn mixer_levels_and_the_two_channels_of_a_split_receiver() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let wm = "sim-wireless-micro";

    let set = ok_json(
        &mcp,
        "mixer_levels",
        json!({ "channel": wm, "fader_db": -4.0, "pan": 0.5, "mute": true }),
    );
    assert_eq!(set["fader_db"], -4.0);
    assert_eq!(set["pan"], 0.5);
    assert_eq!(set["mute"], true);
    let mix = ok_json(
        &mcp,
        "mixer_levels",
        json!({ "channel": "mix", "fader_db": -2.0 }),
    );
    assert_eq!(mix["fader_db"], -2.0);
    for bad in [
        json!({ "channel": wm }),
        json!({ "channel": wm, "fader_db": -20.0 }),
        json!({ "channel": "mix", "mute": true }),
        json!({ "channel": format!("{wm}/tx1"), "mute": true }),
    ] {
        refused(&mcp, "mixer_levels", bad);
    }

    std::thread::sleep(std::time::Duration::from_millis(1_100));
    let split = json!({ "device": wm, "param": "routing", "value": "Split" });
    let (ok, text) = call(&mcp, "set_setting", split);
    assert!(ok, "{text}");
    let state = ok_json(&mcp, "mixer_get", json!({}));
    let ids: Vec<&str> = state["channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["channel"].as_str().unwrap())
        .filter(|c| c.starts_with(wm))
        .collect();
    assert_eq!(ids, [format!("{wm}/tx1"), format!("{wm}/tx2")]);
    for (id, label) in [("tx1", "TX1"), ("tx2", "TX2")] {
        let strip = find_channel(&state, &format!("{wm}/{id}"));
        assert_eq!(strip["label"], label);
        assert_eq!(strip["one_voice"], false);
        assert_eq!(strip["fader_db"], -4.0, "as it was in Merged");
    }
}
