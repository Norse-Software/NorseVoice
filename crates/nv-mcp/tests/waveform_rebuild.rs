//! `get_waveform` while the service builds a missing overview again (ytelse F5, decision 13 of
//! the night of 19 Dec 2026): no bins and an honest note at first, the waveform afterwards.

use norse_rustguard::{GuardBuilder, LogConfig};
use nv_daemon::server::Listener;
use nv_daemon::service::Service;
use nv_daemon::studio::StudioConfig;
use nv_mcp::NorseVoiceMcp;
use nv_record::peaks::peaks_path;
use nv_record::{CivilTime, SampleFormat, Take, TakeOptions, TrackSpec};
use serde_json::{Map, Value as J, json};
use std::fs;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn call(mcp: &NorseVoiceMcp, tool: &str, a: J) -> J {
    let J::Object(m) = a else {
        panic!("arguments must be an object")
    };
    let m: Map<String, J> = m;
    let r = mcp.call_tool_blocking(tool, Some(&m));
    let text = r
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(r.is_error != Some(true), "{tool} failed: {text}");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn get_waveform_says_when_the_overview_is_being_built_again() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::create_dir_all(dir.join("profiles")).unwrap();
    fs::create_dir_all(dir.join("recordings")).unwrap();
    fs::create_dir_all(dir.join("voice-presets")).unwrap();
    let socket = dir.join("run/daemon.sock");

    // An older take (25 s, longer than the service reads raw on a request) with no overview.
    let id = "2026-12-19 0130 Old Take";
    let take_dir = dir.join("recordings").join(id);
    let mut take = Take::create(TakeOptions::new(
        take_dir.clone(),
        "Old Take",
        48_000,
        CivilTime::from_unix_utc(1_800_000_000),
        vec![TrackSpec {
            name: "TX1".into(),
            file_name: "01 TX1.wav".into(),
            sample_format: SampleFormat::Pcm24,
            channels: 1,
        }],
    ))
    .unwrap();
    let frames = 48_000 * 25;
    let s: Vec<f32> = (0..frames).map(|i| (i as f32 * 0.01).sin() * 0.3).collect();
    take.write(0, &s).unwrap();
    take.set_stopped("2026-12-19T01:30:25", None);
    take.finish().unwrap();
    let _ = fs::remove_file(peaks_path(&take_dir, "01 TX1.wav"));

    let guard = GuardBuilder::new("nv-mcp-waveform-rebuild-test")
        .log(LogConfig::off())
        .start_detached();
    let service = Service::new(
        nv_guard::Sentinel::new(guard),
        Some(nv_profile::Store::new(dir.join("profiles"))),
        None,
    );
    service.configure_studio(StudioConfig {
        recordings_dir: Some(dir.join("recordings")),
        voice_presets_dir: Some(dir.join("voice-presets")),
        export_dirs_path: Some(dir.join("export-dirs.toml")),
        logind: nv_daemon::autopause::LogindTarget::Disabled,
    });
    let listener = Listener::bind(&socket, false).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = Arc::clone(&stop);
        let svc = Arc::clone(&service);
        std::thread::spawn(move || {
            listener.serve(&svc, &stop);
            svc.stop_studio();
            svc.remove_all();
        })
    };
    let mcp = NorseVoiceMcp::with_app_config(
        Some(socket.clone()),
        Some(dir.join("config/norse-voice/app.toml")),
    );

    let first = call(
        &mcp,
        "get_waveform",
        json!({ "take": id, "track": "TX1", "points": 100 }),
    );
    assert_eq!(first["rebuilding"], true, "{first}");
    assert_eq!(first["bin_count"], 0);
    assert!(
        first["note"]
            .as_str()
            .unwrap()
            .contains("being built again"),
        "{first}"
    );

    let deadline = Instant::now() + Duration::from_secs(60);
    let ready = loop {
        let wf = call(
            &mcp,
            "get_waveform",
            json!({ "take": id, "track": "TX1", "points": 100 }),
        );
        if wf["bin_count"] == 100 {
            break wf;
        }
        assert!(Instant::now() < deadline, "the overview never came: {wf}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(ready["rebuilding"], false);
    assert_eq!(ready["to_frame"], frames);
    assert!(ready["bins"][10]["max"].as_f64().unwrap() > 0.2);

    stop.store(true, Ordering::SeqCst);
    let _ = UnixStream::connect(&socket);
    thread.join().unwrap();
}
