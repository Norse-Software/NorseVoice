//! Runs the real service (the `nv-daemon` library: the same code as `norse-voiced`) in this process
//! on a socket in a temporary folder, with a simulated PodMic USB and Wireless Micro, and drives the
//! MCP server against it: the tool handlers directly, and once the whole MCP protocol over an
//! in-memory pipe. Every temporary folder is removed afterwards, also when a test fails.

use norse_rustguard::{GuardBuilder, LogConfig};
use nv_daemon::server::Listener;
use nv_daemon::service::Service;
use nv_mcp::NorseVoiceMcp;
use rmcp::ServiceExt;
use rmcp::model::CallToolResult;
use serde_json::{Map, Value as J, json};
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;

/// The service on a temporary socket, stopped and cleaned up on drop.
struct TestService {
    dir: PathBuf,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestService {
    fn start() -> TestService {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nv-mcp-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("profiles")).unwrap();
        let socket = dir.join("run/daemon.sock");

        let guard = GuardBuilder::new("nv-mcp-test")
            .log(LogConfig::off())
            .start_detached();
        let sentinel = nv_guard::Sentinel::new(guard);
        let store = nv_profile::Store::new(dir.join("profiles"));
        let service = Service::new(sentinel, Some(store), None);
        service.add_simulated(&nv_drivers::models::PODMIC_USB);
        service.add_simulated(&nv_drivers::models::WIRELESS_MICRO);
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
        TestService {
            dir,
            socket,
            stop,
            thread: Some(thread),
        }
    }

    fn mcp(&self) -> NorseVoiceMcp {
        NorseVoiceMcp::new(Some(self.socket.clone()))
    }
}

impl Drop for TestService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket); // wakes the blocking accept
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn args(v: J) -> Map<String, J> {
    match v {
        J::Object(m) => m,
        _ => panic!("arguments are an object"),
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

fn ok(mcp: &NorseVoiceMcp, tool: &str, a: J) -> String {
    let (ok, text) = call(mcp, tool, a);
    assert!(ok, "{tool} failed: {text}");
    text
}

fn refused(mcp: &NorseVoiceMcp, tool: &str, a: J) -> String {
    let (ok, text) = call(mcp, tool, a);
    assert!(!ok, "{tool} should have been refused, got: {text}");
    text
}

fn setting(mcp: &NorseVoiceMcp, device: &str, id: &str) -> J {
    let state: J =
        serde_json::from_str(&ok(mcp, "get_device_state", json!({ "device": device }))).unwrap();
    state["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("no setting {id}"))
}

#[test]
fn analyse_status_reads_jobs_and_names_unknown_ones() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let text = refused(&mcp, "analyse_status", json!({ "job": "clean-404" }));
    assert!(text.contains("No analysis job"), "{text}");
    let text = refused(&mcp, "analyse_status", json!({}));
    assert!(text.contains("job"), "{text}");
}

#[test]
fn lists_devices_and_shows_state_with_names_ranges_and_limits() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let devices: J = serde_json::from_str(&ok(&mcp, "list_devices", json!({}))).unwrap();
    let ids: Vec<&str> = devices["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["sim-podmic-usb", "sim-wireless-micro"]);

    let gain = setting(&mcp, "sim-podmic-usb", "input.gain");
    assert_eq!(gain["kind"], "number");
    assert_eq!(gain["unit"], "dB");
    assert_eq!(gain["value"], 40.0);
    assert_eq!(gain["max_change_per_call"], 6.0);
    assert_eq!(gain["writable"], true);
    // Write-verified on the real microphone (D17.50); a plain simulation writes it anyway.
    assert_eq!(gain["verification"], "write-verified");
    let routing = setting(&mcp, "sim-wireless-micro", "routing");
    assert_eq!(routing["choices"], json!(["Merged", "Split"]));
    assert_eq!(routing["value"], "Merged");

    let text = refused(&mcp, "get_device_state", json!({ "device": "nope" }));
    assert!(text.contains("nope"), "{text}");
}

#[test]
fn small_steps_pass_and_big_steps_are_refused() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let d = "sim-podmic-usb";
    let text = ok(
        &mcp,
        "set_setting",
        json!({ "device": d, "param": "input.gain", "value": 46 }),
    );
    assert!(text.contains("now 46 dB (was 40 dB)"), "{text}");
    let text = refused(
        &mcp,
        "set_setting",
        json!({ "device": d, "param": "input.gain", "value": 53 }),
    );
    assert!(text.contains("at most 6 dB"), "{text}");
    assert_eq!(setting(&mcp, d, "input.gain")["value"], 46.0);

    // Percent: a tenth of 0..100, from the factory 69.8 %.
    refused(
        &mcp,
        "set_setting",
        json!({ "device": d, "param": "exciter.amount", "value": 55 }),
    );
    ok(
        &mcp,
        "set_setting",
        json!({ "device": d, "param": "exciter.amount", "value": "60 %" }),
    );

    // Choice names become indices.
    let text = ok(
        &mcp,
        "set_setting",
        json!({ "device": "sim-wireless-micro", "param": "routing", "value": "split" }),
    );
    assert!(text.contains("now Split (was Merged)"), "{text}");

    // A value that is not a number is refused before anything is sent.
    let text = refused(
        &mcp,
        "set_setting",
        json!({ "device": d, "param": "input.gain", "value": "loud" }),
    );
    assert!(
        text.contains("takes a number from 22 dB to 63 dB"),
        "{text}"
    );
}

#[test]
fn mute_and_capabilities_the_device_does_not_have() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let text = ok(
        &mcp,
        "mute",
        json!({ "device": "sim-podmic-usb", "on": true }),
    );
    assert!(text.contains("Mute") && text.contains("now on"), "{text}");
    assert_eq!(setting(&mcp, "sim-podmic-usb", "input.mute")["value"], true);
    let text = refused(
        &mcp,
        "mute",
        json!({ "device": "sim-wireless-micro", "on": true }),
    );
    assert!(text.contains("no mute control"), "{text}");
    // D4: the Wireless Micro has no compressor.
    let text = refused(
        &mcp,
        "set_setting",
        json!({ "device": "sim-wireless-micro", "param": "comp.threshold", "value": -20 }),
    );
    assert!(text.contains("no setting called"), "{text}");
}

#[test]
fn at_most_five_writes_per_second() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    for on in [true, false, true, false, true] {
        ok(
            &mcp,
            "mute",
            json!({ "device": "sim-podmic-usb", "on": on }),
        );
    }
    let text = refused(
        &mcp,
        "mute",
        json!({ "device": "sim-podmic-usb", "on": false }),
    );
    assert!(text.contains("at most 5 changes per second"), "{text}");
    assert!(text.contains("Try again in"), "{text}");
    // The refused write did not happen.
    assert_eq!(setting(&mcp, "sim-podmic-usb", "input.mute")["value"], true);
    // Reads are not limited.
    ok(&mcp, "list_devices", json!({}));
    // A separate process (here: a separate server) has its own budget.
    ok(
        &svc.mcp(),
        "mute",
        json!({ "device": "sim-podmic-usb", "on": false }),
    );
}

#[test]
fn profiles_are_saved_only_under_new_names_and_can_be_applied() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let d = "sim-podmic-usb";
    ok(
        &mcp,
        "save_profile",
        json!({ "device": d, "name": "Evening" }),
    );
    let text = refused(
        &mcp,
        "save_profile",
        json!({ "device": d, "name": "evening " }),
    );
    assert!(
        text.contains("Overwriting a profile needs the person to confirm it in Norse Voice"),
        "{text}"
    );
    let list = ok(&mcp, "list_profiles", json!({}));
    assert!(
        list.contains("\"Evening\"") && list.contains("podmic-usb"),
        "{list}"
    );

    ok(
        &mcp,
        "set_setting",
        json!({ "device": d, "param": "input.gain", "value": 44 }),
    );
    let text = ok(
        &mcp,
        "apply_profile",
        json!({ "device": d, "name": "Evening" }),
    );
    assert!(text.contains("now match"), "{text}");
    assert_eq!(setting(&mcp, d, "input.gain")["value"], 40.0);
    // The service's own check: a PodMic profile does not fit a Wireless Micro.
    refused(
        &mcp,
        "apply_profile",
        json!({ "device": "sim-wireless-micro", "name": "Evening" }),
    );
}

#[test]
fn invalid_profile_calls_do_not_waste_rate_limit_tokens() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    let d = "sim-podmic-usb";

    ok(
        &mcp,
        "save_profile",
        json!({ "device": d, "name": "Valid" }),
    );
    std::thread::sleep(std::time::Duration::from_millis(1050));

    // Rejected profile saves/applies must not consume any of the 5 writes/sec tokens.
    let too_long = "x".repeat(65);
    assert!(
        refused(
            &mcp,
            "save_profile",
            json!({ "device": d, "name": too_long })
        )
        .contains("at most 64 characters")
    );
    assert!(
        refused(
            &mcp,
            "save_profile",
            json!({ "device": d, "name": "bad\nname" })
        )
        .contains("control characters")
    );
    assert!(
        refused(
            &mcp,
            "apply_profile",
            json!({ "device": d, "name": "MissingProfile" })
        )
        .contains("no profile called")
    );
    assert!(
        refused(
            &mcp,
            "apply_profile",
            json!({ "device": "sim-wireless-micro", "name": "Valid" })
        )
        .contains("model")
    );

    // All 5 write tokens must still be available.
    for on in [true, false, true, false, true] {
        ok(&mcp, "mute", json!({ "device": d, "on": on }));
    }
}

#[test]
fn all_tools_have_accurate_read_only_and_destructive_annotations() {
    let tools = nv_mcp::tool_list();
    assert_eq!(tools.len(), 126);
    let expected_ro = [
        "analyse_status",
        "check_for_updates",
        "check_target",
        "edit_history",
        "export_status",
        "find_breaths",
        "find_clicks",
        "find_fillers",
        "find_pops",
        "find_silences",
        "get_audio_status",
        "get_device_state",
        "get_kept_settings",
        "get_script",
        "get_take",
        "get_transcript",
        "get_transmitter_notifications",
        "get_voice_mix",
        "get_waveform",
        "list_audio_sources",
        "list_chapters",
        "list_devices",
        "list_export_presets",
        "list_line_takes",
        "list_models",
        "list_profiles",
        "list_soundboard_hits",
        "list_takes",
        "list_voice_presets",
        "match_voice",
        "measure_loudness",
        "mixer_get",
        "mixer_meters",
        "processing_status",
        "prompter_status",
        "read_meters",
        "soundboard_credits",
        "soundboard_library_list",
        "soundboard_list",
        "soundboard_list_sound_recipes",
        "soundboard_status",
        "studio_status",
        "voice_fx_get",
        "voice_fx_list",
    ];
    for t in &tools {
        let ann = t.annotations.as_ref().expect("every tool has annotations");
        assert_eq!(
            ann.destructive_hint,
            Some(false),
            "tool {} must not be destructive",
            t.name
        );
        let should_be_ro = expected_ro.contains(&t.name.as_ref());
        assert_eq!(
            ann.read_only_hint,
            Some(should_be_ro),
            "unexpected read_only_hint for tool {}",
            t.name
        );
    }
}

#[test]
fn missing_arguments_unknown_tools_and_no_service_are_explained() {
    let svc = TestService::start();
    let mcp = svc.mcp();
    assert!(refused(&mcp, "set_setting", json!({ "device": "sim-podmic-usb" })).contains("param"));
    assert!(refused(&mcp, "flash_firmware", json!({})).contains("no tool called"));
    let gone = NorseVoiceMcp::new(Some(svc.dir.join("nothing-here.sock")));
    let text = refused(&gone, "list_devices", json!({}));
    assert!(
        text.contains("did not answer") && text.contains("Nothing was changed"),
        "{text}"
    );
}

async fn send(w: &mut (impl tokio::io::AsyncWrite + Unpin), v: J) {
    use tokio::io::AsyncWriteExt;
    let mut line = v.to_string();
    line.push('\n');
    w.write_all(line.as_bytes()).await.unwrap();
}

#[test]
fn speaks_mcp_over_a_pipe() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let svc = TestService::start();
    let mcp = svc.mcp();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (sr, sw) = tokio::io::split(server);
        let running =
            tokio::spawn(async move { mcp.serve((sr, sw)).await.unwrap().waiting().await });
        let (cr, mut cw) = tokio::io::split(client);
        let mut lines = BufReader::new(cr).lines();
        send(
            &mut cw,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0" }
                }
            }),
        )
        .await;
        let init: J = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "norse-voice-mcp");
        assert!(init["result"]["capabilities"]["tools"].is_object());
        // The service has voice effects switched off (D17.58): neither here nor in the list.
        let told = init["result"]["instructions"].as_str().unwrap();
        assert!(told.contains("Norse Voice") && !told.contains("voice_fx"));
        send(
            &mut cw,
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await;

        send(
            &mut cw,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        )
        .await;
        let list: J = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let mut names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "add_chapter",
                "add_marker",
                "analyse_cancel",
                "analyse_start",
                "analyse_status",
                "apply_profile",
                "cancel_model_download",
                "cancel_processing",
                "check_for_updates",
                "check_target",
                "choose_chapter_reading",
                "choose_line_take",
                "choose_version",
                "clean_line_gaps",
                "clear_take",
                "cut",
                "cut_after_playhead",
                "cut_before_playhead",
                "cut_unused_takes",
                "cut_words",
                "delete_piece",
                "download_model",
                "edit_batch",
                "edit_history",
                "enhance_take",
                "export_cancel",
                "export_status",
                "export_take",
                "fill_room_tone",
                "find_breaths",
                "find_clicks",
                "find_fillers",
                "find_pops",
                "find_silences",
                "fix_pops",
                "get_audio_status",
                "get_device_state",
                "get_kept_settings",
                "get_script",
                "get_take",
                "get_transcript",
                "get_transmitter_notifications",
                "get_voice_mix",
                "get_waveform",
                "list_audio_sources",
                "list_chapters",
                "list_devices",
                "list_export_presets",
                "list_line_takes",
                "list_models",
                "list_profiles",
                "list_soundboard_hits",
                "list_takes",
                "list_voice_presets",
                "load_script",
                "match_voice",
                "measure_loudness",
                "mixer_ab",
                "mixer_block",
                "mixer_copy_ab",
                "mixer_get",
                "mixer_levels",
                "mixer_meters",
                "mixer_preset",
                "mixer_set",
                "mixer_set_many",
                "mixer_undo",
                "move_chapter",
                "mute",
                "processing_status",
                "prompter_prev_line",
                "prompter_set",
                "prompter_status",
                "read_meters",
                "record_marker",
                "record_pause",
                "record_request_resume",
                "record_request_start",
                "record_stop",
                "reduce_breaths",
                "remove_chapter",
                "remove_marker",
                "remove_soundboard_hit",
                "rename_chapter",
                "rename_part",
                "rename_take",
                "request_retake_chapter",
                "restore_cut",
                "restore_soundboard_hit",
                "save_profile",
                "save_voice_preset",
                "set_setting",
                "set_transmitter_notifications",
                "set_voice_mix",
                "shift_track",
                "silence_range",
                "soundboard_configure_pad",
                "soundboard_create_bank",
                "soundboard_credits",
                "soundboard_export_bank",
                "soundboard_generate_sound",
                "soundboard_import_bank",
                "soundboard_import_folder",
                "soundboard_library_list",
                "soundboard_list",
                "soundboard_list_sound_recipes",
                "soundboard_play",
                "soundboard_put_library_clip",
                "soundboard_set_clip_info",
                "soundboard_set_level",
                "soundboard_status",
                "soundboard_stop",
                "soundboard_stop_all",
                "soundboard_undo",
                "split_at",
                "split_part",
                "studio_status",
                "tighten_pauses",
                "transcribe_take",
                "undo_assistant_edit",
            ]
        );

        send(
            &mut cw,
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {
                    "name": "set_setting",
                    "arguments": { "device": "sim-podmic-usb", "param": "input.gain", "value": 63 }
                }
            }),
        )
        .await;
        let res: J = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(res["result"]["isError"], true, "{res}");
        assert!(
            res["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("at most 6 dB")
        );

        drop(cw);
        drop(lines);
        let _ = running.await;
    });
}

/// The tools in the tables of a document, with their arguments and whether each is optional.
fn tools_in(doc: &str) -> std::collections::BTreeMap<String, Vec<(String, bool)>> {
    use std::collections::BTreeMap;

    let mut doc_tools: BTreeMap<String, Vec<(String, bool)>> = BTreeMap::new();

    for line in doc.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("| `") {
            continue;
        }
        // Split on unescaped `|` so `\|` inside enum docs stays inside column 2.
        let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
        let inner = inner.strip_suffix('|').unwrap_or(inner);
        let mut cols = Vec::new();
        let mut cur = String::new();
        let mut prev_backslash = false;
        for ch in inner.chars() {
            if ch == '|' && !prev_backslash {
                cols.push(cur.trim().to_owned());
                cur.clear();
            } else {
                cur.push(ch);
            }
            prev_backslash = ch == '\\' && !prev_backslash;
        }
        cols.push(cur.trim().to_owned());
        // Tool tables have 4 columns: | `tool` | args | active | description |
        if cols.len() != 4 {
            continue;
        }
        let tool_name = cols[0].trim_matches('`').to_owned();
        assert!(
            !tool_name.is_empty(),
            "empty tool name in docs/mcp.md row: {line}"
        );
        assert_eq!(
            cols[2], "active",
            "tool {tool_name} in docs/mcp.md must have status 'active', got {:?}",
            cols[2]
        );
        assert!(
            !cols[3].is_empty(),
            "tool {tool_name} in docs/mcp.md has an empty description"
        );

        // Strip parenthesized enum/range notes (e.g. "(`true` \| `false`)") so only argument
        // names remain before extracting backticked tokens.
        let mut top_level = String::with_capacity(cols[1].len());
        let mut depth = 0usize;
        for ch in cols[1].chars() {
            match ch {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ if depth == 0 => top_level.push(ch),
                _ => {}
            }
        }

        let mut args = Vec::new();
        let mut rest = top_level.as_str();
        while let Some(start) = rest.find('`') {
            let after = &rest[start + 1..];
            let Some(end) = after.find('`') else {
                let args_col = &cols[1];
                panic!("unclosed backtick in docs/mcp.md args for {tool_name}: {args_col}");
            };
            let raw_arg = &after[..end];
            let optional = raw_arg.ends_with('?');
            let arg_name = raw_arg.trim_end_matches('?').to_owned();
            if !arg_name.is_empty() && arg_name != "–" {
                args.push((arg_name, optional));
            }
            rest = &after[end + 1..];
        }

        assert!(
            doc_tools.insert(tool_name.clone(), args).is_none(),
            "duplicate tool {tool_name} in docs/mcp.md"
        );
    }
    doc_tools
}

/// `docs/mcp.md` has the tools there are by default; those of voice effects, hidden until
/// `config.toml` switches them on (D17.58), are in `data/`.
#[test]
fn docs_mcp_md_has_exact_one_to_one_parity_with_tool_list() {
    use nv_ipc::Experimental;

    let shown = nv_mcp::tool_list_for(Experimental::default());
    parity(&tools_in(include_str!("../../../docs/mcp.md")), &shown);
    let hidden: Vec<_> = nv_mcp::tool_list_for(Experimental { voice_fx: true })
        .into_iter()
        .filter(|t| shown.iter().all(|s| s.name != t.name))
        .collect();
    assert_eq!(hidden.len(), 6);
    parity(
        &tools_in(include_str!("data/voice-effect-tools.md")),
        &hidden,
    );
}

fn parity(
    doc_tools: &std::collections::BTreeMap<String, Vec<(String, bool)>>,
    tools: &[rmcp::model::Tool],
) {
    use std::collections::BTreeSet;

    let code_names: BTreeSet<String> = tools.iter().map(|t| t.name.to_string()).collect();
    let doc_names: BTreeSet<String> = doc_tools.keys().cloned().collect();

    assert_eq!(
        code_names, doc_names,
        "1:1 mismatch between tool_list() and docs/mcp.md"
    );

    for t in tools {
        let name = t.name.as_ref();
        let doc_args = &doc_tools[name];
        let doc_arg_names: BTreeSet<String> = doc_args.iter().map(|(a, _)| a.clone()).collect();
        let schema_props: BTreeSet<String> = t
            .input_schema
            .get("properties")
            .and_then(|v| v.as_object())
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        assert_eq!(
            schema_props, doc_arg_names,
            "argument set mismatch for tool {name} between tool_list() and docs/mcp.md"
        );

        let required_fields: BTreeSet<String> = t
            .input_schema
            .get("required")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        for req in &required_fields {
            let entry = doc_args.iter().find(|(a, _)| a == req).unwrap_or_else(|| {
                panic!("required arg {req} missing from docs/mcp.md for {name}")
            });
            assert!(
                !entry.1,
                "required arg {req} for {name} must not have '?' in docs/mcp.md"
            );
        }
    }
}
