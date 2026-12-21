//! Rate limit on the processing tools (F13) and the `auto_pause_set` tool (F32), against the real
//! service in this process.

use norse_rustguard::{GuardBuilder, LogConfig};
use nv_daemon::server::Listener;
use nv_daemon::service::Service;
use nv_daemon::studio::StudioConfig;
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
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestService {
    fn start() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-mcp-limits-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("profiles")).unwrap();
        fs::create_dir_all(dir.join("recordings")).unwrap();
        fs::create_dir_all(dir.join("voice-presets")).unwrap();
        let socket = dir.join("run/daemon.sock");
        let guard = GuardBuilder::new("nv-mcp-limits-test")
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
            stop,
            thread: Some(thread),
        }
    }

    fn mcp(&self) -> NorseVoiceMcp {
        NorseVoiceMcp::with_app_config(
            Some(self.socket.clone()),
            Some(self.dir.join("config/app.toml")),
        )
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

fn call(mcp: &NorseVoiceMcp, tool: &str, a: J) -> (bool, String) {
    let J::Object(m): J = a else { panic!("object") };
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

#[test]
fn the_five_processing_tools_count_against_five_writes_per_second() {
    let calls: [(&str, J); 5] = [
        ("enhance_take", json!({ "take": "nope" })),
        ("transcribe_take", json!({ "take": "nope" })),
        ("cancel_processing", json!({ "job": "job-99" })),
        ("download_model", json!({ "id": "not-a-model" })),
        ("cancel_model_download", json!({ "id": "not-a-model" })),
    ];
    for (tool, a) in calls {
        let svc = TestService::start();
        let mcp = svc.mcp();
        // Five calls fit in the budget (they fail for other reasons), the sixth is limited.
        for _ in 0..5 {
            let (_, text) = call(&mcp, tool, a.clone());
            assert!(
                !text.contains("at most 5 changes per second"),
                "{tool}: {text}"
            );
        }
        let (ok, text) = call(&mcp, tool, a.clone());
        assert!(!ok, "{tool}");
        assert!(
            text.contains("at most 5 changes per second"),
            "{tool}: {text}"
        );
    }
}
