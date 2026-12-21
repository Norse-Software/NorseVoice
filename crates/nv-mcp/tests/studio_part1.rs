//! Tests for Part 1 Studio, Audio, Meter, Marker, and Transmitter Notification MCP tools (D16/D17).
//!
//! Runs against:
//! 1. The real `nv-daemon` `Service` in-process on a temporary Unix socket (testing transport,
//!    pending confirmation enforcement, immediate pause/stop, markers, mixer meters, and
//!    `app.toml` transmitter notifications).
//! 2. A mock IPC server on a temporary Unix socket (testing `AudioSources`, `AudioStatus`,
//!    live `Meters` stream sampling, stream closure / zero lingering leases, and timeout safety).

use norse_rustguard::{GuardBuilder, LogConfig};
use nv_daemon::server::Listener;
use nv_daemon::service::Service;
use nv_daemon::studio::StudioConfig;
use nv_ipc::{
    AudioNode, AudioSource, AudioStatus, BluetoothProfile, Client, Event, MeterPoint, MonitorMode,
    MonitorStatus, OutputInfo, OutputKind, PlaybackState, PlaybackStatus, Request, Response, recv,
    send,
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
use std::time::{Duration, Instant};

struct TestService {
    dir: PathBuf,
    socket: PathBuf,
    app_config: PathBuf,
    service: Arc<Service>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestService {
    fn start() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-mcp-studio-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("profiles")).unwrap();
        fs::create_dir_all(dir.join("recordings")).unwrap();
        fs::create_dir_all(dir.join("voice-presets")).unwrap();
        let socket = dir.join("run/daemon.sock");
        let app_config = dir.join("config/norse-voice/app.toml");

        let guard = GuardBuilder::new("nv-mcp-studio-test")
            .log(LogConfig::off())
            .start_detached();
        let sentinel = nv_guard::Sentinel::new(guard);
        let store = nv_profile::Store::new(dir.join("profiles"));
        let service = Service::new(sentinel, Some(store), None);
        service.configure_studio(StudioConfig {
            recordings_dir: Some(dir.join("recordings")),
            voice_presets_dir: Some(dir.join("voice-presets")),
            export_dirs_path: Some(dir.join("export-dirs.toml")),
            ..StudioConfig::default()
        });
        service.assume_pipewire();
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
            service,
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

#[test]
fn transmitter_notifications_read_toggle_and_rate_limit() {
    let svc = TestService::start();
    let mcp = svc.mcp();

    // Default when app.toml does not exist yet is enabled = true.
    let initial = ok_json(&mcp, "get_transmitter_notifications", json!({}));
    assert_eq!(initial["enabled"], true);
    assert_eq!(initial["is_default"], true);
    assert_eq!(initial["config_key"], "transmitter_messages");

    // Disable notifications; file is created atomically.
    let off = ok_json(
        &mcp,
        "set_transmitter_notifications",
        json!({ "on": false }),
    );
    assert_eq!(off["enabled"], false);
    assert_eq!(off["was"], true);

    let after = ok_json(&mcp, "get_transmitter_notifications", json!({}));
    assert_eq!(after["enabled"], false);
    assert_eq!(after["is_default"], false);

    // Invalid argument type is rejected cleanly.
    let err = refused(
        &mcp,
        "set_transmitter_notifications",
        json!({ "on": "yes" }),
    );
    assert!(err.contains("true or false"), "{err}");

    // Rate limit (5 writes/sec) applies to set_transmitter_notifications too.
    for on in [true, false, true, false] {
        ok_json(&mcp, "set_transmitter_notifications", json!({ "on": on }));
    }
    let err = refused(&mcp, "set_transmitter_notifications", json!({ "on": true }));
    assert!(err.contains("at most 5 changes per second"), "{err}");
}

#[test]
fn studio_transport_enforces_pending_confirmation_and_allows_immediate_pause_stop_and_markers() {
    let svc = TestService::start();
    let mcp = svc.mcp();

    let status = ok_json(&mcp, "studio_status", json!({}));
    assert_eq!(status["state"], "idle");
    assert!(status["disk_left_hours"].as_f64().unwrap() > 0.0);
    assert!(status["pending"].as_array().unwrap().is_empty());
    assert_eq!(status["following_state"], "voice-only");
    assert_eq!(status["lagging"], false);

    // Switch prompter to follow-voice on a separate MCP client bucket: studio_status surfaces CPU note.
    let mcp_follow = svc.mcp();
    let _ = ok_json(
        &mcp_follow,
        "prompter_set",
        json!({ "mode": "follow-voice" }),
    );
    let follow_status = ok_json(&mcp_follow, "studio_status", json!({}));
    assert_eq!(follow_status["following_state"], "voice-only");
    assert_eq!(follow_status["lagging"], false);
    assert_eq!(follow_status["follow_on_cpu"], true);
    assert_eq!(follow_status["follow_note"], "Runs on CPU, may lag");
    let _ = ok_json(&mcp_follow, "prompter_set", json!({ "mode": "manual" }));

    // Pause / stop / record_marker fail cleanly when no recording is active.
    let mcp_idle = svc.mcp();
    assert!(refused(&mcp_idle, "record_pause", json!({})).contains("recording"));
    assert!(refused(&mcp_idle, "record_stop", json!({})).contains("recording"));
    assert!(refused(&mcp_idle, "record_marker", json!({})).contains("recording"));

    // record_request_start ALWAYS creates a pending request and NEVER starts recording.
    let req_start = ok_json(
        &mcp,
        "record_request_start",
        json!({ "name": "Episode 13", "sources": ["sim-podmic-usb"], "count_in_secs": 0 }),
    );
    assert_eq!(req_start["status"], "pending");
    let start_id = req_start["pending_id"].as_str().unwrap().to_owned();
    assert!(
        req_start["summary"]
            .as_str()
            .unwrap()
            .contains("Episode 13"),
        "{req_start}"
    );
    assert_eq!(ok_json(&mcp, "studio_status", json!({}))["state"], "idle");

    // Only the app/person confirming the pending request starts recording.
    let mut app = svc.app_client();
    let resp = app
        .call(&Request::StudioConfirmPending {
            id: start_id,
            confirm_token: None,
        })
        .unwrap();
    match resp {
        Response::StudioPendingResolved {
            status: Some(s), ..
        } => {
            assert_eq!(s.state, nv_ipc::StudioTransportState::Recording);
        }
        other => panic!("unexpected confirm response: {other:?}"),
    }

    let rec_status = ok_json(&mcp, "studio_status", json!({}));
    assert_eq!(rec_status["state"], "recording");
    let take_id = rec_status["take_id"].as_str().unwrap().to_owned();
    assert_eq!(rec_status["take_name"], "Episode 13");

    // Place a mistake marker at the current recording position (by assistant).
    let live_marker = ok_json(
        &mcp,
        "record_marker",
        json!({ "label": "cough", "kind": "mistake" }),
    );
    assert_eq!(live_marker["kind"], "mistake");
    assert_eq!(live_marker["label"], "cough");
    assert_eq!(live_marker["by"], "assistant");
    assert!(live_marker["frame"].is_u64());
    assert!(live_marker["at_secs"].is_f64());

    // record_pause takes effect immediately without confirmation.
    let paused = ok_json(&mcp, "record_pause", json!({ "reason": "check levels" }));
    assert_eq!(paused["state"], "paused");
    assert_eq!(paused["paused_by"], "assistant");
    assert_eq!(paused["pause_count"], 1);

    // pick_up mode requires pick_up_from or pick_up_from_frame, and rejects passing both.
    let err = refused(&mcp, "record_request_resume", json!({ "mode": "pick_up" }));
    assert!(err.contains("pick_up_from"), "{err}");
    let err = refused(
        &mcp,
        "record_request_resume",
        json!({ "mode": "pick_up", "pick_up_from": 0.5, "pick_up_from_frame": 24_000 }),
    );
    assert!(err.contains("not both"), "{err}");

    // null pick_up_from with mode="here" is treated as omitted.
    let err_add_while_paused = refused(
        &mcp,
        "add_marker",
        json!({ "take": take_id, "at": 0.5, "label": "bad" }),
    );
    assert!(
        err_add_while_paused.contains("record_marker"),
        "{err_add_while_paused}"
    );

    // Conflicting at + at_frame is rejected before consuming rate limit.
    let err_conflict = refused(
        &mcp,
        "add_marker",
        json!({ "take": take_id, "at": 0.5, "at_frame": 24_000 }),
    );
    assert!(err_conflict.contains("not both"), "{err_conflict}");

    // record_request_resume ALWAYS returns pending and NEVER auto-resumes.
    let req_resume = ok_json(
        &mcp,
        "record_request_resume",
        json!({ "mode": "here", "pick_up_from": null }),
    );
    assert_eq!(req_resume["status"], "pending");
    let resume_id = req_resume["pending_id"].as_str().unwrap().to_owned();
    assert_eq!(ok_json(&mcp, "studio_status", json!({}))["state"], "paused");

    // App confirms resume -> back to recording.
    match app
        .call(&Request::StudioConfirmPending {
            id: resume_id,
            confirm_token: None,
        })
        .unwrap()
    {
        Response::StudioPendingResolved {
            status: Some(s), ..
        } => {
            assert_eq!(s.state, nv_ipc::StudioTransportState::Recording);
        }
        other => panic!("unexpected resume confirm: {other:?}"),
    }

    // record_stop takes effect immediately without confirmation.
    let stopped = ok_json(&mcp, "record_stop", json!({}));
    assert_eq!(stopped["state"], "stopped");
    assert_eq!(stopped["take_id"], take_id);
    assert_eq!(stopped["stopped_by"], "assistant");
    assert_eq!(stopped["count_in_left_secs"], J::Null);

    // Wait past the 1-second write window before adding two more markers.
    std::thread::sleep(Duration::from_millis(1050));

    // add_marker on the stopped take using hh:mm:ss.mmm timestamp and using exact frame.
    let m1 = ok_json(
        &mcp,
        "add_marker",
        json!({ "take": take_id, "at": "00:00:01.500", "label": "intro" }),
    );
    assert_eq!(m1["take"], take_id);
    assert_eq!(m1["frame"], 72_000);
    assert_eq!(m1["at_secs"], 1.5);
    assert_eq!(m1["kind"], "user");
    assert_eq!(m1["by"], "assistant");

    let m2 = ok_json(
        &mcp,
        "add_marker",
        json!({ "take": take_id, "at_frame": 24_000, "kind": "mistake", "label": "pop" }),
    );
    assert_eq!(m2["frame"], 24_000);
    assert_eq!(m2["at_secs"], 0.5);
    assert_eq!(m2["kind"], "mistake");
    assert_eq!(m2["by"], "assistant");

    // Verify markers are persisted in the take via IPC.
    match app
        .call(&Request::StudioGetTake {
            take: take_id.clone(),
        })
        .unwrap()
    {
        Response::StudioTake { take } => {
            assert!(
                take.markers
                    .iter()
                    .any(|m| m.label == "intro" && m.frame == 72_000),
                "{:?}",
                take.markers
            );
            assert!(
                take.markers
                    .iter()
                    .any(|m| m.label == "pop" && m.frame == 24_000),
                "{:?}",
                take.markers
            );
        }
        other => panic!("unexpected StudioGetTake response: {other:?}"),
    }

    // Audio status and mixer meters without source also work cleanly against the real daemon.
    let audio = ok_json(&mcp, "get_audio_status", json!({}));
    assert_eq!(audio["running"], false);
    assert_eq!(audio["available"], true);
    assert_eq!(audio["monitors"], json!([]));
    assert_eq!(audio["playback"], J::Null);

    let mixer_meters = ok_json(&mcp, "read_meters", json!({ "seconds": 2 }));
    assert_eq!(mixer_meters["mode"], "mixer");
    let channels: Vec<&str> = mixer_meters["channels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["channel"].as_str().unwrap())
        .collect();
    assert!(channels.contains(&"sim-podmic-usb"), "{channels:?}");
    assert!(channels.contains(&"mix"), "{channels:?}");

    // Refused source meter read leaves zero leases behind.
    let err = refused(&mcp, "read_meters", json!({ "source": "sim-podmic-usb" }));
    assert!(err.contains("simulated"), "{err}");
    assert_eq!(svc.service.meter_streams(), 0);
}

/// Spawns a single-use or multi-connection mock daemon on a temporary socket to verify
/// `list_audio_sources`, `get_audio_status`, and live `read_meters` stream lifecycle/cleanup.
struct MockAudioDaemon {
    dir: PathBuf,
    socket: PathBuf,
    meter_stream_closed: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockAudioDaemon {
    fn start(stall_meters: bool) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-mcp-mock-audio-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let meter_stream_closed = Arc::new(AtomicBool::new(false));
        let closed_flag = Arc::clone(&meter_stream_closed);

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
                        Request::AudioSources => {
                            let _ = send(
                                &mut w,
                                &Response::AudioSources {
                                    sources: vec![
                                        AudioSource {
                                            name: "alsa_input.usb-RODE_PodMic_USB".into(),
                                            serial: Some(41),
                                            description: "PodMic USB".into(),
                                            channels: Some(1),
                                            device: Some("usb-3-2".into()),
                                        },
                                        AudioSource {
                                            name: "bluez_input.11_22_33".into(),
                                            serial: Some(42),
                                            description: "Headset Mic".into(),
                                            channels: Some(1),
                                            device: None,
                                        },
                                    ],
                                },
                            );
                        }
                        Request::AudioStatus => {
                            let _ = send(
                                &mut w,
                                &Response::AudioStatus {
                                    status: AudioStatus {
                                        running: true,
                                        available: true,
                                        reason: None,
                                        backend: Some("fake".into()),
                                        pipewire_version: Some("1.0.0".into()),
                                        rate: Some(48_000),
                                        nodes: vec![AudioNode {
                                            device: "pw:bluez_input.11_22_33".into(),
                                            node: Some("bluez_input.11_22_33".into()),
                                            channels: Some(1),
                                            rate: Some(48_000),
                                            error: None,
                                        }],
                                        output: Some(OutputKind::Headphones),
                                        crashes: 0,
                                        monitors: vec![MonitorStatus {
                                            device: "pw:bluez_input.11_22_33".into(),
                                            enabled: true,
                                            mode: MonitorMode::ProcessedLowLatency,
                                            level_db: -18.0,
                                            headphones_confirmed: true,
                                            feedback_tripped: false,
                                            latency_ms: Some(184.5),
                                            output: Some(OutputInfo {
                                                sink_name: Some(
                                                    "bluez_output.11_22_33.a2dp-sink".into(),
                                                ),
                                                description: Some("Bluetooth Headphones".into()),
                                                kind: OutputKind::Headphones,
                                                port_name: Some("headphone-output".into()),
                                                is_bluetooth: true,
                                                bluetooth_profile: Some(BluetoothProfile::A2dp),
                                                is_default: true,
                                                latency_ms: Some(180),
                                                warnings: vec![
                                                    "Bluetooth output adds latency".into(),
                                                ],
                                            }),
                                            warnings: vec!["Bluetooth output adds latency".into()],
                                            blocked_reason: None,
                                            requested_quantum: Some(256),
                                            actual_quantum: Some(256),
                                            realtime_priority: Some(true),
                                            lower_delay_available: Some(true),
                                        }],
                                        playback: Some(Box::new(PlaybackState {
                                            state: PlaybackStatus::Playing,
                                            dir: Some(PathBuf::from("recordings/ep-1")),
                                            frame: 24_000,
                                            total_frames: 96_000,
                                            rate: 48_000,
                                            range_from: None,
                                            range_to: None,
                                            raw: false,
                                            error: None,
                                            warnings: vec!["Bluetooth output adds latency".into()],
                                        })),
                                        loop_measure: true,
                                    },
                                },
                            );
                        }
                        Request::Meters { device, points: _ } => {
                            let _ = send(&mut w, &Response::Subscribed);
                            if stall_meters {
                                // Wait until the client closes the socket (EOF on read or error on write).
                                let mut buf = String::new();
                                let _ = r.read_line(&mut buf);
                                closed_flag.store(true, Ordering::SeqCst);
                                break;
                            }
                            let samples = [
                                (0.1, -18.0, -22.0, false),
                                (0.2, -0.05, -14.0, true),
                                (0.3, -12.0, -19.0, false),
                                (0.4, -15.0, -20.0, false),
                            ];
                            for (t, peak, rms, clip) in samples {
                                if send(
                                    &mut w,
                                    &Event::Meter {
                                        device: device.clone(),
                                        t,
                                        points: vec![MeterPoint {
                                            id: "in.1".into(),
                                            peak_db: peak,
                                            true_peak_db: None,
                                            rms_db: rms,
                                            lufs_m: Some(-18.5),
                                            lufs_s: Some(-19.0),
                                            clip,
                                        }],
                                    },
                                )
                                .is_err()
                                {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            // Wait for client disconnect so we verify the client drops its lease.
                            let mut buf = String::new();
                            let _ = r.read_line(&mut buf);
                            closed_flag.store(true, Ordering::SeqCst);
                            break;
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
            meter_stream_closed,
            handle: Some(handle),
        }
    }
}

use std::io::BufRead;

impl Drop for MockAudioDaemon {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
        if let Some(h) = self.handle.take() {
            drop(h);
        }
    }
}

fn wait_closed(flag: &AtomicBool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if flag.load(Ordering::SeqCst) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    flag.load(Ordering::SeqCst)
}

#[test]
fn mock_daemon_lists_sources_samples_meters_and_releases_lease_immediately() {
    let mock = MockAudioDaemon::start(false);
    let mcp = NorseVoiceMcp::new(Some(mock.socket.clone()));

    let sources = ok_json(&mcp, "list_audio_sources", json!({}));
    let list = sources["sources"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["id"], "usb-3-2");
    assert_eq!(list[0]["pw_id"], "pw:alsa_input.usb-RODE_PodMic_USB");
    assert_eq!(list[1]["id"], "pw:bluez_input.11_22_33");
    assert_eq!(list[1]["device"], J::Null);

    let audio = ok_json(&mcp, "get_audio_status", json!({}));
    assert_eq!(audio["running"], true);
    assert_eq!(audio["rate"], 48_000);
    assert_eq!(audio["output"], "headphones");
    assert_eq!(audio["monitors"][0]["device"], "pw:bluez_input.11_22_33");
    assert_eq!(audio["monitors"][0]["enabled"], true);
    assert_eq!(audio["monitors"][0]["mode"], "processed-low-latency");
    assert_eq!(audio["monitors"][0]["output"]["bluetooth_profile"], "a2dp");
    assert_eq!(audio["playback"]["state"], "playing");
    assert_eq!(audio["playback"]["frame"], 24_000);
    assert_eq!(audio["playback"]["total_frames"], 96_000);

    let meters = ok_json(
        &mcp,
        "read_meters",
        json!({ "source": "pw:bluez_input.11_22_33", "samples": 3, "duration_ms": 1000 }),
    );
    assert_eq!(meters["mode"], "source_sample");
    assert_eq!(meters["samples_collected"], 3);
    assert_eq!(meters["points"][0]["id"], "in.1");
    assert_eq!(meters["points"][0]["clip"], true);
    assert!((meters["points"][0]["max_peak_db"].as_f64().unwrap() + 0.05).abs() < 0.01);
    assert!((meters["points"][0]["peak_db"].as_f64().unwrap() + 12.0).abs() < 0.01);

    assert!(
        wait_closed(&mock.meter_stream_closed),
        "read_meters must close the meter stream before returning so no lease lingers"
    );
}

#[test]
fn mock_daemon_stalled_meter_stream_times_out_cleanly_and_closes_socket() {
    let mock = MockAudioDaemon::start(true);
    let mcp = NorseVoiceMcp::new(Some(mock.socket.clone()));

    let err = refused(
        &mcp,
        "read_meters",
        json!({ "source": "pw:bluez_input.11_22_33", "samples": 2, "duration_ms": 100 }),
    );
    assert!(err.contains("No meter readings arrived"), "{err}");
    assert!(
        wait_closed(&mock.meter_stream_closed),
        "stalled read_meters must still close the meter stream and release the lease"
    );
}
