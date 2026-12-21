//! Recording Studio, audio sources/meters, and transmitter notification tools (Part 1, D16/D17).

use crate::NorseVoiceMcp;
use crate::tools::{
    Args, Conn, missing, ok_json, open_client, read_only, str_arg, tool, unexpected, write,
};
use nv_ipc::{
    AudioStatus, Event, EventsStop, FollowState, MeterPoint, PendingConfirmation, PrompterMode,
    PrompterState, Request, Response, ResumeMode, StudioCaller, StudioMarker, StudioMarkerKind,
    StudioStatus, VoiceMixStatus,
};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Map, Value as J, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const APP_CONFIG_FILE: &str = "app.toml";
const TRANSMITTER_KEY: &str = "transmitter_messages";

const DEFAULT_METER_SAMPLES: usize = 5;
const MAX_METER_SAMPLES: usize = 30;
const DEFAULT_METER_DURATION_MS: u64 = 400;
const MIN_METER_DURATION_MS: u64 = 50;
const MAX_METER_DURATION_MS: u64 = 3000;

/// Part 1 studio, audio, and transmitter notification tools.
pub(crate) fn tool_list() -> Vec<Tool> {
    vec![
        tool(
            "list_audio_sources",
            "List available PipeWire audio capture sources (name, description, serial, channel \
             count, and matching Norse Voice device id when one is connected). Probes the audio \
             engine briefly and shuts it down immediately.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "get_audio_status",
            "Check the audio engine's state: whether it is currently running, whether it is \
             available, backend, PipeWire version, sample rate, open nodes, live monitoring \
             status, playback state, and crash count. Never starts the engine.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "read_meters",
            "Read a short sample of audio level meters (peak_db, rms_db, clip) for a specific \
             source (device id or \"pw:<node.name>\"), or read the studio mixer's channel meters \
             when source is omitted. Closes any meter stream immediately before returning so no \
             engine lease remains open.",
            json!({
                "type": "object",
                "properties": {
                    "source": {
                        "type": "string",
                        "description": "Optional source id from list_audio_sources or list_devices (for example \"sim-podmic-usb\" or \"pw:<node.name>\"). When omitted, reads studio mixer channel meters."
                    },
                    "device": {
                        "type": "string",
                        "description": "Alias for source, used only when source is omitted."
                    },
                    "points": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional meter point ids when reading a source (for example [\"in.1\", \"in.2\"]); empty reads all points."
                    },
                    "samples": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 30,
                        "description": "How many meter frames to sample from a source (1 to 30, default 5)."
                    },
                    "duration_ms": {
                        "type": "integer",
                        "minimum": 50,
                        "maximum": 3000,
                        "description": "Maximum sampling window in milliseconds for a source (50 to 3000, default 400)."
                    },
                    "seconds": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 30,
                        "description": "Optional averaging window in seconds (1 to 30) when reading studio mixer meters (when source is omitted)."
                    }
                }
            }),
            read_only(),
        ),
        tool(
            "get_transmitter_notifications",
            "Read whether desktop notifications are enabled when a supported microphone or a \
             wireless transmitter connects or disconnects (transmitter_messages in app.toml, on \
             by default).",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "get_voice_mix",
            "Read the \"Norse Voice Mix\" source (\"Make the mix available to other programs\"): \
             whether the switch is on, whether the PipeWire source node norse_voice.mix exists, \
             which devices' microphones are in it, and any error. Starts nothing.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "set_voice_mix",
            "Turn \"Make the mix available to other programs\" on or off. While on, Norse Voice \
             keeps every connected microphone open (the microphone is in use, even with the app \
             closed) and publishes the studio mix (processed voices, soundboard, mix fader and \
             limiter, the same as Mix.wav) as the PipeWire source \"Norse Voice Mix\", which the \
             person picks as the microphone in OBS, Discord or Audacity. The system's default \
             microphone is never changed. Remembered across restarts. While on, soundboard_play \
             needs \"Allow the assistant to trigger soundboard clips\". Counts as one write \
             toward the rate limit.",
            json!({
                "type": "object",
                "properties": {
                    "on": {
                        "type": "boolean",
                        "description": "true to publish the Norse Voice Mix source, false to remove it."
                    }
                },
                "required": ["on"]
            }),
            write(),
        ),
        tool(
            "set_transmitter_notifications",
            "Enable or disable desktop notifications when a supported microphone or a wireless \
             transmitter connects or disconnects (updates transmitter_messages in app.toml; the \
             app and tray reload it automatically). Counts as one write toward the rate limit.",
            json!({
                "type": "object",
                "properties": {
                    "on": {
                        "type": "boolean",
                        "description": "true to enable microphone and transmitter connect/disconnect notifications, false to disable them."
                    }
                },
                "required": ["on"]
            }),
            write(),
        ),
        tool(
            "studio_status",
            "Read the Recording Studio's current status: transport state (idle, count-in, \
             recording, paused, stopped), active or last take, position in seconds and frames, \
             pause info, remaining disk space in hours, connected transmitters, loudness, \
             teleprompter Follow-voice state (following_state, lagging, follow_note), and any \
             pending confirmation requests.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "record_request_start",
            "Request permission to start a new recording in Recording Studio. ALWAYS returns a \
             pending confirmation that the person must approve in the app; never starts \
             recording on its own.",
            json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Optional take title, for example \"Episode 13\"."
                    },
                    "sources": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of source ids (device id or \"pw:<node.name>\"). When omitted, uses the studio's selected or connected sources."
                    },
                    "count_in_secs": {
                        "type": "number",
                        "minimum": 0,
                        "maximum": 10,
                        "description": "Optional count-in duration in seconds (0 to 10)."
                    }
                }
            }),
            write(),
        ),
        tool(
            "record_pause",
            "Pause the active recording immediately (no confirmation needed; audio recorded so \
             far stays safe on disk). Marked as paused by the assistant.",
            json!({
                "type": "object",
                "properties": {
                    "reason": {
                        "type": "string",
                        "description": "Optional short reason for pausing."
                    }
                }
            }),
            write(),
        ),
        tool(
            "record_request_resume",
            "Request permission to resume a paused recording. ALWAYS returns a pending \
             confirmation that the person must approve in the app; never resumes \
             recording on its own.",
            json!({
                "type": "object",
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["here", "pick_up", "pick-up"],
                        "description": "How to resume: \"here\" (default) continues from the pause point; \"pick_up\" restarts from an earlier point."
                    },
                    "pick_up_from": {
                        "type": ["number", "string"],
                        "description": "Timestamp in seconds or \"hh:mm:ss.mmm\" to pick up from when mode is \"pick_up\"."
                    },
                    "pick_up_from_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw frame position to pick up from when mode is \"pick_up\" (alternative to pick_up_from)."
                    },
                    "preroll_secs": {
                        "type": "number",
                        "minimum": 0,
                        "maximum": 10,
                        "description": "Optional pre-roll duration in seconds (0 to 10, default 0)."
                    }
                }
            }),
            write(),
        ),
        tool(
            "record_stop",
            "Stop the active or paused recording cleanly and close its files immediately (no \
             confirmation needed).",
            json!({ "type": "object", "properties": {} }),
            write(),
        ),
        tool(
            "record_marker",
            "Place a marker at the current recording position (while recording or paused), \
             attributed to the assistant.",
            json!({
                "type": "object",
                "properties": {
                    "label": {
                        "type": "string",
                        "description": "Optional marker label."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["user", "mistake"],
                        "description": "Marker kind: \"user\" (default) or \"mistake\"."
                    }
                }
            }),
            write(),
        ),
        tool(
            "add_marker",
            "Add a marker to an existing stopped take at a given timestamp (seconds or \
             \"hh:mm:ss.mmm\") or exact raw frame, attributed to the assistant.",
            json!({
                "type": "object",
                "properties": {
                    "take": {
                        "type": "string",
                        "description": "Take id of an existing stopped take."
                    },
                    "at": {
                        "type": ["number", "string"],
                        "description": "Position in seconds (for example 12.5) or \"hh:mm:ss.mmm\"."
                    },
                    "at_frame": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Exact raw frame position (alternative to \"at\")."
                    },
                    "label": {
                        "type": "string",
                        "description": "Optional marker label."
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["user", "mistake"],
                        "description": "Marker kind: \"user\" (default) or \"mistake\"."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
    ]
}

/// Dispatches a Part 1 tool call, returning `None` if `name` belongs elsewhere.
pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    args: &Args,
) -> Option<Result<CallToolResult, String>> {
    match name {
        "list_audio_sources" => Some(list_audio_sources(server)),
        "get_audio_status" => Some(get_audio_status(server)),
        "read_meters" => Some(read_meters(server, args)),
        "get_transmitter_notifications" => Some(get_transmitter_notifications(server)),
        "set_transmitter_notifications" => Some(set_transmitter_notifications(server, args)),
        "get_voice_mix" => Some(get_voice_mix(server)),
        "set_voice_mix" => Some(set_voice_mix(server, args)),
        "studio_status" => Some(studio_status(server)),
        "record_request_start" => Some(record_request_start(server, args)),
        "record_pause" => Some(record_pause(server, args)),
        "record_request_resume" => Some(record_request_resume(server, args)),
        "record_stop" => Some(record_stop(server)),
        "record_marker" => Some(record_marker(server, args)),
        "add_marker" => Some(add_marker(server, args)),
        _ => None,
    }
}

// -------------------------------------------------------------------------------------------------
// Audio sources, status & meters
// -------------------------------------------------------------------------------------------------

fn list_audio_sources(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let sources = match c.call(&Request::AudioSources)? {
        Response::AudioSources { sources } => sources,
        other => return Err(unexpected(&other)),
    };
    let list: Vec<J> = sources
        .iter()
        .map(|s| {
            let pw_id = nv_ipc::pipewire_source_id(&s.name);
            let id = s.device.clone().unwrap_or_else(|| pw_id.clone());
            json!({
                "id": id,
                "pw_id": pw_id,
                "name": s.name,
                "description": s.description,
                "serial": s.serial,
                "channels": s.channels,
                "device": s.device,
            })
        })
        .collect();
    let note = if list.is_empty() {
        "No PipeWire audio capture sources were found."
    } else {
        "Pass \"id\" (or \"pw_id\") to read_meters or record_request_start."
    };
    Ok(ok_json(&json!({
        "sources": list,
        "note": note,
    })))
}

fn get_audio_status(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let status = match c.call(&Request::AudioStatus)? {
        Response::AudioStatus { status } => status,
        other => return Err(unexpected(&other)),
    };
    let note = if !status.available {
        format!(
            "The audio engine is unavailable: {}.",
            status.reason.as_deref().unwrap_or("switched off")
        )
    } else if status.running {
        format!(
            "The audio engine is running ({} open node(s)).",
            status.nodes.len()
        )
    } else {
        "The audio engine is idle (not running until meters or recording need it).".to_owned()
    };
    Ok(ok_json(&json!({
        "running": status.running,
        "available": status.available,
        "reason": status.reason,
        "backend": status.backend,
        "pipewire_version": status.pipewire_version,
        "rate": status.rate,
        "nodes": status.nodes,
        "output": status.output,
        "crashes": status.crashes,
        "monitors": status.monitors,
        "playback": status.playback,
        "note": note,
    })))
}

enum MeterStreamMsg {
    Frame { t: f64, points: Vec<MeterPoint> },
    Audio(AudioStatus),
    Ended(Option<String>),
}

/// Ensures the meter stream is stopped and its reader thread joined before returning.
struct MeterStreamGuard {
    stopper: EventsStop,
    reader: Option<JoinHandle<()>>,
}

impl MeterStreamGuard {
    fn close(mut self) {
        self.stopper.stop();
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

impl Drop for MeterStreamGuard {
    fn drop(&mut self) {
        self.stopper.stop();
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

fn read_meters(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let source = match opt_str_arg(args, "source")? {
        Some(s) => Some(s),
        None => opt_str_arg(args, "device")?,
    };
    let Some(source) = source else {
        let seconds = opt_u32_range(args, "seconds", 1, 30)?;
        let mut c = Conn::open(server)?;
        let channels = match c.call(&Request::StudioMixerMeters { seconds })? {
            Response::StudioMixerMeters { channels } => channels,
            other => return Err(unexpected(&other)),
        };
        return Ok(ok_json(&json!({
            "mode": "mixer",
            "seconds": seconds,
            "channels": channels,
            "note": "Read studio mixer channel meters. Pass \"source\" to sample live input meters from a specific device or PipeWire node.",
        })));
    };

    let points = opt_string_array(args, "points")?;
    let max_samples = opt_u64_range(args, "samples", 1, MAX_METER_SAMPLES as u64)?
        .map_or(DEFAULT_METER_SAMPLES, |v| v as usize);
    let duration_ms = opt_u64_range(
        args,
        "duration_ms",
        MIN_METER_DURATION_MS,
        MAX_METER_DURATION_MS,
    )?
    .unwrap_or(DEFAULT_METER_DURATION_MS);

    let client = open_client(server)?;
    let mut events = client
        .into_meters(source, points)
        .map_err(|e| e.to_string())?;
    let stopper = events.stopper().map_err(|e| {
        format!(
            "Could not prepare meter stream stopper: {e}. Check get_audio_status and try again."
        )
    })?;
    let (tx, rx) = mpsc::channel::<MeterStreamMsg>();

    let reader = std::thread::Builder::new()
        .name("nv-mcp-meters".into())
        .spawn(move || {
            loop {
                match events.next_event() {
                    Ok(Some(Event::Meter { t, points, .. })) => {
                        if tx.send(MeterStreamMsg::Frame { t, points }).is_err() {
                            break;
                        }
                    }
                    Ok(Some(Event::AudioChanged { status })) => {
                        if tx.send(MeterStreamMsg::Audio(status)).is_err() {
                            break;
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        let _ = tx.send(MeterStreamMsg::Ended(None));
                        break;
                    }
                    Err(e) => {
                        let _ = tx.send(MeterStreamMsg::Ended(Some(e.to_string())));
                        break;
                    }
                }
            }
        })
        .map_err(|e| {
            format!("Could not start the meter reader: {e}. Nothing was changed; try again.")
        })?;

    let guard = MeterStreamGuard {
        stopper,
        reader: Some(reader),
    };

    let deadline = Instant::now() + Duration::from_millis(duration_ms);
    let mut frames: Vec<(f64, Vec<MeterPoint>)> = Vec::with_capacity(max_samples);
    let mut last_audio: Option<AudioStatus> = None;
    let mut stream_error: Option<String> = None;

    while frames.len() < max_samples {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        match rx.recv_timeout(remaining) {
            Ok(MeterStreamMsg::Frame { t, points }) => frames.push((t, points)),
            Ok(MeterStreamMsg::Audio(status)) => last_audio = Some(status),
            Ok(MeterStreamMsg::Ended(err)) => {
                stream_error = err;
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                break;
            }
        }
    }

    // Close the stream and join the reader thread BEFORE returning so zero leases remain.
    guard.close();

    if frames.is_empty() {
        let why = last_audio
            .as_ref()
            .and_then(|s| s.reason.as_deref())
            .or_else(|| {
                last_audio.as_ref().and_then(|s| {
                    s.nodes
                        .iter()
                        .find(|n| n.device == source)
                        .and_then(|n| n.error.as_deref())
                })
            })
            .or(stream_error.as_deref());
        return match why {
            Some(reason) => Err(format!(
                "No meter readings arrived from {source:?}: {reason}. The stream was closed."
            )),
            None => Err(format!(
                "No meter readings arrived from {source:?} within {duration_ms} ms. Check that \
                 the source is active, then try again."
            )),
        };
    }

    let summary = summarize_meter_frames(&frames);
    let t_secs = frames.last().map(|(t, _)| *t).unwrap_or(0.0);
    Ok(ok_json(&json!({
        "mode": "source_sample",
        "source": source,
        "samples_collected": frames.len(),
        "t_secs": t_secs,
        "points": summary,
        "note": "Sampled live meters and closed the stream; no engine lease remains open.",
    })))
}

fn summarize_meter_frames(frames: &[(f64, Vec<MeterPoint>)]) -> Vec<J> {
    struct Acc {
        latest: MeterPoint,
        max_peak_db: f32,
        any_clip: bool,
    }
    let mut order: Vec<String> = Vec::new();
    let mut map: HashMap<String, Acc> = HashMap::new();
    for (_, points) in frames {
        for p in points {
            match map.get_mut(&p.id) {
                Some(acc) => {
                    acc.max_peak_db = acc.max_peak_db.max(p.peak_db);
                    acc.any_clip |= p.clip;
                    acc.latest = p.clone();
                }
                None => {
                    order.push(p.id.clone());
                    map.insert(
                        p.id.clone(),
                        Acc {
                            max_peak_db: p.peak_db,
                            any_clip: p.clip,
                            latest: p.clone(),
                        },
                    );
                }
            }
        }
    }
    order
        .into_iter()
        .filter_map(|id| map.remove(&id))
        .map(|acc| {
            let p = acc.latest;
            json!({
                "id": p.id,
                "peak_db": p.peak_db,
                "max_peak_db": acc.max_peak_db,
                "rms_db": p.rms_db,
                "lufs_m": p.lufs_m,
                "lufs_s": p.lufs_s,
                "clip": acc.any_clip,
            })
        })
        .collect()
}

// -------------------------------------------------------------------------------------------------
// Transmitter notifications (D16 / sendervarsel)
// -------------------------------------------------------------------------------------------------

fn default_app_config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("norse-voice").join(APP_CONFIG_FILE))
}

fn resolve_app_config_path(server: &NorseVoiceMcp) -> Result<PathBuf, String> {
    server
        .app_config()
        .map(Path::to_path_buf)
        .or_else(default_app_config_path)
        .ok_or_else(|| {
            "Could not locate app.toml: neither XDG_CONFIG_HOME nor HOME is set. Start the \
             assistant from your desktop session."
                .to_owned()
        })
}

/// Reads `transmitter_messages` from `app.toml`. Returns `(enabled, is_default, warning)`.
fn load_transmitter_messages(path: &Path) -> (bool, bool, Option<String>) {
    match fs::read_to_string(path) {
        Ok(text) => match text.parse::<toml::Table>() {
            Ok(table) => match table.get(TRANSMITTER_KEY) {
                Some(toml::Value::Boolean(on)) => (*on, false, None),
                Some(_) => (
                    true,
                    true,
                    Some(format!(
                        "{TRANSMITTER_KEY} in {} is not a boolean; Norse Voice treats it as enabled.",
                        path.display()
                    )),
                ),
                None => (true, true, None),
            },
            Err(e) => (
                true,
                true,
                Some(format!(
                    "{} could not be parsed ({e}); Norse Voice falls back to enabled.",
                    path.display()
                )),
            ),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (true, true, None),
        Err(e) => (
            true,
            true,
            Some(format!(
                "{} could not be read ({e}); Norse Voice falls back to enabled.",
                path.display()
            )),
        ),
    }
}

/// Writes `transmitter_messages` atomically to `app.toml`, preserving any other keys.
/// Refuses to overwrite an existing file that does not parse as valid TOML.
fn save_transmitter_messages(path: &Path, on: bool) -> Result<bool, String> {
    let (was, mut table) = match fs::read_to_string(path) {
        Ok(text) => {
            let parsed = text.parse::<toml::Table>().map_err(|e| {
                format!(
                    "Did not change {TRANSMITTER_KEY}: {} could not be parsed ({e}), so it was \
                     left untouched. Fix or remove that file first.",
                    path.display()
                )
            })?;
            let prev = parsed
                .get(TRANSMITTER_KEY)
                .and_then(toml::Value::as_bool)
                .unwrap_or(true);
            (prev, parsed)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (true, toml::Table::new()),
        Err(e) => {
            return Err(format!(
                "Could not read {}: {e}. Nothing was changed.",
                path.display()
            ));
        }
    };

    table.insert(TRANSMITTER_KEY.into(), toml::Value::Boolean(on));
    let rendered = toml::to_string(&table)
        .map_err(|e| format!("Could not serialize app settings: {e}. Nothing was changed."))?;

    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            format!(
                "The app settings path {} is missing a folder name, so nothing was changed.",
                path.display()
            )
        })?;
    fs::create_dir_all(dir).map_err(|e| {
        format!(
            "Could not create {}: {e}. Nothing was changed.",
            dir.display()
        )
    })?;

    static TMP_COUNTER: AtomicU32 = AtomicU32::new(0);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".{APP_CONFIG_FILE}.{}.{seq}.tmp",
        std::process::id()
    ));
    fs::write(&tmp, rendered).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!(
            "Could not write {}: {e}. Nothing was changed.",
            tmp.display()
        )
    })?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!(
            "Could not update {}: {e}. Check folder permissions and try again.",
            path.display()
        )
    })?;
    Ok(was)
}

fn get_transmitter_notifications(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let path = resolve_app_config_path(server)?;
    let (enabled, is_default, warning) = load_transmitter_messages(&path);
    let mut out = Map::new();
    out.insert("enabled".into(), json!(enabled));
    out.insert("config_key".into(), json!(TRANSMITTER_KEY));
    out.insert("is_default".into(), json!(is_default));
    if let Some(w) = warning {
        out.insert("warning".into(), json!(w));
    }
    out.insert(
        "note".into(),
        json!(
            "Controls desktop notifications when a supported microphone or a wireless transmitter \
             connects or disconnects (D16, D17.2, D17.62). Use set_transmitter_notifications to change it."
        ),
    );
    Ok(ok_json(&J::Object(out)))
}

fn set_transmitter_notifications(
    server: &NorseVoiceMcp,
    args: &Args,
) -> Result<CallToolResult, String> {
    let on = bool_arg(args, "on")?;
    let path = resolve_app_config_path(server)?;
    server.take_write()?;
    let was = save_transmitter_messages(&path, on)?;
    Ok(ok_json(&json!({
        "enabled": on,
        "was": was,
        "config_key": TRANSMITTER_KEY,
        "note": "Saved to app.toml; the Norse Voice app and tray reload this setting automatically.",
    })))
}

// -------------------------------------------------------------------------------------------------
// Norse Voice Mix (D17.54)
// -------------------------------------------------------------------------------------------------

fn voice_mix_json(status: &VoiceMixStatus) -> J {
    let note = if !status.on {
        "Norse Voice Mix is off: no source is published and no microphone is held open for it."
            .to_owned()
    } else if let Some(e) = &status.error {
        e.clone()
    } else if !status.active {
        "Norse Voice Mix is switched on and is starting.".to_owned()
    } else if status.devices.is_empty() {
        "Norse Voice Mix is on, but no microphone is connected: the source gives silence until \
         one is plugged in."
            .to_owned()
    } else {
        "Norse Voice Mix is on: the person chooses \"Norse Voice Mix\" as the microphone in OBS, \
         Discord or Audacity. The microphone is in use while it is on."
            .to_owned()
    };
    json!({
        "on": status.on,
        "active": status.active,
        "node": status.node,
        "description": status.description,
        "devices": status.devices,
        "error": status.error,
        "underruns": status.underruns,
        "dropped": status.dropped,
        "note": note,
    })
}

fn get_voice_mix(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    match c.call(&Request::VoiceMixStatus)? {
        Response::VoiceMix { status } => Ok(ok_json(&voice_mix_json(&status))),
        other => Err(unexpected(&other)),
    }
}

fn set_voice_mix(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let on = bool_arg(args, "on")?;
    let mut c = Conn::open(server)?;
    server.take_write()?;
    match c.call(&Request::VoiceMixSet { on })? {
        Response::VoiceMix { status } => Ok(ok_json(&voice_mix_json(&status))),
        Response::Error { message } => Err(message),
        other => Err(unexpected(&other)),
    }
}

// -------------------------------------------------------------------------------------------------
// Studio transport & confirmation safety
// -------------------------------------------------------------------------------------------------

fn studio_status_json(status: &StudioStatus, prompter: Option<&PrompterState>, note: &str) -> J {
    let disk_left_hours = status.disk_left_secs.map(|s| s as f64 / 3600.0);
    let follow_state = prompter.map_or(FollowState::VoiceOnly, |p| p.follow_state);
    let follow_on_cpu = prompter.is_some_and(|p| p.follow_on_cpu);
    let lagging = follow_state == FollowState::Lagging;
    let follow_note = prompter
        .filter(|p| p.mode == PrompterMode::FollowVoice && p.follow_on_cpu)
        .map(|_| "Runs on CPU, may lag");
    json!({
        "state": status.state,
        "take_id": status.take_id,
        "take_name": status.take_name,
        "take_dir": status.take_dir,
        "rate": status.rate,
        "position_frames": status.position_frames,
        "position_secs": status.position_secs,
        "paused_secs": status.paused_secs,
        "paused_by": status.paused_by,
        "stopped_by": status.stopped_by,
        "count_in_left_secs": status.count_in_left_secs,
        "auto_pause": status.auto_pause,
        "pause_count": status.pause_count,
        "disk_free_bytes": status.disk_free_bytes,
        "disk_left_secs": status.disk_left_secs,
        "disk_left_hours": disk_left_hours,
        "sound_lost_secs": status.sound_lost_secs,
        "sources": status.sources,
        "transmitters": status.transmitters,
        "lufs_m": status.lufs_m,
        "lufs_s": status.lufs_s,
        "lufs_i": status.lufs_i,
        "auto_pause_config": status.auto_pause_config,
        "allow_agent_mixer_during_recording": status.allow_agent_mixer_during_recording,
        "following_state": follow_state,
        "follow_state": follow_state,
        "lagging": lagging,
        "follow_on_cpu": follow_on_cpu,
        "follow_note": follow_note,
        "pending": status.pending,
        "note": note,
    })
}

fn pending_json(pending: &PendingConfirmation, note: &str) -> J {
    json!({
        "status": "pending",
        "pending_id": pending.id,
        "summary": pending.summary,
        "expires_in_secs": pending.expires_in_secs,
        "pending": pending,
        "note": note,
    })
}

fn studio_status(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    let status = match c.call(&Request::StudioStatus)? {
        Response::StudioStatus { status } => status,
        other => return Err(unexpected(&other)),
    };
    let prompter = match c.call(&Request::StudioPrompterStatus) {
        Ok(Response::StudioPrompter { state }) => Some(state),
        _ => None,
    };
    let note = if !status.pending.is_empty() {
        format!(
            "{} pending confirmation request(s) await approval in the Norse Voice app.",
            status.pending.len()
        )
    } else {
        "Read studio status.".to_owned()
    };
    Ok(ok_json(&studio_status_json(
        &status,
        prompter.as_ref(),
        &note,
    )))
}

fn record_request_start(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let name = opt_str_arg(args, "name")?.map(str::to_owned);
    let sources = opt_string_array(args, "sources")?;
    let count_in_secs = opt_f32_range(args, "count_in_secs", 0.0, 10.0)?;

    let mut c = Conn::open(server)?;
    server.take_write()?;
    // Safety (D17.10, D17.29): MCP only ever sends StudioRequestStart, never StudioStart.
    let pending = match c.call(&Request::StudioRequestStart {
        name,
        sources,
        count_in_secs,
    })? {
        Response::StudioPending { pending } => pending,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&pending_json(
        &pending,
        "Recording has NOT started. Ask the person to confirm the request in Norse Voice (app or \
         tray) before it expires, then call studio_status to see when it starts.",
    )))
}

fn record_pause(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let reason = opt_str_arg(args, "reason")?.map(str::to_owned);
    let mut c = Conn::open(server)?;
    server.take_write()?;
    let status = match c.call(&Request::StudioPause {
        by: StudioCaller::Agent,
        reason,
    })? {
        Response::StudioTransport { status } => status,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&studio_status_json(
        &status,
        None,
        "Recording paused immediately by the assistant. All audio recorded so far is safe on \
         disk. Use record_request_resume when ready to ask the person to resume.",
    )))
}

fn record_request_resume(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let mode = match opt_str_arg(args, "mode")? {
        Some(raw) => parse_resume_mode(raw)?,
        None => ResumeMode::Here,
    };
    let preroll_secs = opt_f32_range(args, "preroll_secs", 0.0, 10.0)?.unwrap_or(0.0);
    let explicit_frame = opt_u64_arg(args, "pick_up_from_frame")?;
    let pick_up_time = args.get("pick_up_from").filter(|v| !v.is_null());

    if explicit_frame.is_some() && pick_up_time.is_some() {
        return Err("Pass either \"pick_up_from\" or \"pick_up_from_frame\", not both.".into());
    }
    if mode == ResumeMode::Here && (explicit_frame.is_some() || pick_up_time.is_some()) {
        return Err(
            "\"pick_up_from\" and \"pick_up_from_frame\" can only be used when mode is \"pick_up\"."
                .into(),
        );
    }

    let mut c = Conn::open(server)?;
    let pick_up_from = match mode {
        ResumeMode::Here => None,
        ResumeMode::PickUp => {
            if let Some(frame) = explicit_frame {
                Some(frame)
            } else if let Some(raw) = pick_up_time {
                let secs = parse_time_secs(raw, "pick_up_from")?;
                let status = match c.call(&Request::StudioStatus)? {
                    Response::StudioStatus { status } => status,
                    other => return Err(unexpected(&other)),
                };
                if status.rate == 0 {
                    return Err(
                        "Cannot convert pick_up_from seconds to frames because no take rate is \
                         known right now; pass pick_up_from_frame instead."
                            .into(),
                    );
                }
                Some(secs_to_frame(secs, status.rate))
            } else {
                return Err(
                    "Pick-up resume requires \"pick_up_from\" (seconds or \"hh:mm:ss.mmm\") or \
                     \"pick_up_from_frame\"."
                        .into(),
                );
            }
        }
    };

    server.take_write()?;
    // Safety (D17.29): MCP only ever sends StudioRequestResume, never StudioResume.
    let pending = match c.call(&Request::StudioRequestResume {
        mode,
        pick_up_from,
        preroll_secs,
    })? {
        Response::StudioPending { pending } => pending,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&pending_json(
        &pending,
        "Recording has NOT resumed. Ask the person to confirm the request in Norse Voice (app or \
         tray) before it expires, then call studio_status to see when it resumes.",
    )))
}

fn record_stop(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    let mut c = Conn::open(server)?;
    server.take_write()?;
    let status = match c.call(&Request::StudioStop {
        by: StudioCaller::Agent,
    })? {
        Response::StudioTransport { status } => status,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&studio_status_json(
        &status,
        None,
        "Recording stopped cleanly by the assistant and take files were closed.",
    )))
}

// -------------------------------------------------------------------------------------------------
// Markers
// -------------------------------------------------------------------------------------------------

fn marker_json(marker: &StudioMarker, rate: u32, take: Option<&str>, note: &str) -> J {
    let at_secs = if rate > 0 {
        Some(marker.frame as f64 / f64::from(rate))
    } else {
        None
    };
    let mut o = Map::new();
    if let Some(t) = take {
        o.insert("take".into(), json!(t));
    }
    o.insert("id".into(), json!(marker.id));
    o.insert("frame".into(), json!(marker.frame));
    o.insert("at_secs".into(), json!(at_secs));
    o.insert("kind".into(), json!(marker.kind));
    o.insert("label".into(), json!(marker.label));
    o.insert("by".into(), json!(marker.by));
    o.insert("note".into(), json!(note));
    J::Object(o)
}

fn record_marker(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let label = opt_str_arg(args, "label")?.map(str::to_owned);
    let kind = match opt_str_arg(args, "kind")? {
        Some(raw) => parse_marker_kind(raw)?,
        None => StudioMarkerKind::User,
    };
    let mut c = Conn::open(server)?;
    server.take_write()?;
    let marker = match c.call(&Request::StudioRecordMarker {
        label,
        kind,
        by: StudioCaller::Agent,
    })? {
        Response::StudioMarkerAdded { marker } => marker,
        other => return Err(unexpected(&other)),
    };
    let rate = match c.call(&Request::StudioStatus) {
        Ok(Response::StudioStatus { status }) => status.rate,
        _ => 0,
    };
    Ok(ok_json(&marker_json(
        &marker,
        rate,
        None,
        "Placed marker at the current recording position.",
    )))
}

fn add_marker(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let label = opt_str_arg(args, "label")?.map(str::to_owned);
    let kind = match opt_str_arg(args, "kind")? {
        Some(raw) => parse_marker_kind(raw)?,
        None => StudioMarkerKind::User,
    };
    let explicit_frame = opt_u64_arg(args, "at_frame")?;
    let at_val = args.get("at").filter(|v| !v.is_null());
    if explicit_frame.is_some() && at_val.is_some() {
        return Err("Pass either \"at\" or \"at_frame\", not both.".into());
    }
    if explicit_frame.is_none() && at_val.is_none() {
        return Err(missing("at"));
    }

    let mut c = Conn::open(server)?;
    let status = match c.call(&Request::StudioStatus)? {
        Response::StudioStatus { status } => status,
        other => return Err(unexpected(&other)),
    };
    if status.take_id.as_deref() == Some(take)
        && matches!(
            status.state,
            nv_ipc::StudioTransportState::Recording
                | nv_ipc::StudioTransportState::CountIn
                | nv_ipc::StudioTransportState::Paused
        )
    {
        return Err(format!(
            "Take {take:?} is currently recording or paused. Use record_marker to place a marker \
             at the current recording position, or stop the recording first."
        ));
    }
    let detail = match c.call(&Request::StudioGetTake {
        take: take.to_owned(),
    })? {
        Response::StudioTake { take } => take,
        other => return Err(unexpected(&other)),
    };
    let rate = detail.summary.rate;
    let at_frame = match explicit_frame {
        Some(frame) => frame,
        None => {
            let secs = parse_time_secs(at_val.expect("checked above"), "at")?;
            if rate == 0 {
                return Err(format!(
                    "Take {take:?} has no known sample rate, so \"at\" cannot be converted; pass \
                     \"at_frame\" instead."
                ));
            }
            secs_to_frame(secs, rate)
        }
    };

    server.take_write()?;
    let marker = match c.call(&Request::StudioAddTakeMarker {
        take: take.to_owned(),
        at_frame,
        label,
        kind,
        by: StudioCaller::Agent,
    })? {
        Response::StudioMarkerAdded { marker } => marker,
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&marker_json(
        &marker,
        rate,
        Some(take),
        "Added marker to take.",
    )))
}

// -------------------------------------------------------------------------------------------------
// Argument & time parsing helpers
// -------------------------------------------------------------------------------------------------

pub(crate) fn opt_str_arg<'a>(args: &'a Args, name: &str) -> Result<Option<&'a str>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::String(s)) if !s.trim().is_empty() => Ok(Some(s.trim())),
        Some(J::String(_)) => Err(format!(
            "The argument {name:?} is empty; omit it or give a non-empty value."
        )),
        Some(_) => Err(format!("The argument {name:?} must be text.")),
    }
}

pub(crate) fn bool_arg(args: &Args, name: &str) -> Result<bool, String> {
    match args.get(name) {
        Some(J::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("The argument {name:?} must be true or false.")),
        None => Err(missing(name)),
    }
}

fn opt_u64_arg(args: &Args, name: &str) -> Result<Option<u64>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("The argument {name:?} must be a whole number >= 0.")),
        Some(_) => Err(format!(
            "The argument {name:?} must be a whole number >= 0."
        )),
    }
}

fn opt_u64_range(args: &Args, name: &str, min: u64, max: u64) -> Result<Option<u64>, String> {
    let Some(v) = opt_u64_arg(args, name)? else {
        return Ok(None);
    };
    if !(min..=max).contains(&v) {
        return Err(format!(
            "The argument {name:?} must be between {min} and {max} (got {v})."
        ));
    }
    Ok(Some(v))
}

pub(crate) fn opt_u32_range(
    args: &Args,
    name: &str,
    min: u32,
    max: u32,
) -> Result<Option<u32>, String> {
    let Some(v) = opt_u64_range(args, name, u64::from(min), u64::from(max))? else {
        return Ok(None);
    };
    Ok(Some(v as u32))
}

pub(crate) fn opt_f32_range(
    args: &Args,
    name: &str,
    min: f32,
    max: f32,
) -> Result<Option<f32>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Number(n)) => {
            let Some(f) = n.as_f64().filter(|x| x.is_finite()) else {
                return Err(format!("The argument {name:?} must be a finite number."));
            };
            let v = f as f32;
            if !(min..=max).contains(&v) {
                return Err(format!(
                    "The argument {name:?} must be between {min} and {max} (got {f})."
                ));
            }
            Ok(Some(v))
        }
        Some(_) => Err(format!("The argument {name:?} must be a number.")),
    }
}

fn opt_string_array(args: &Args, name: &str) -> Result<Vec<String>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(Vec::new()),
        Some(J::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(format!(
                        "Every item in {name:?} must be a non-empty string."
                    ));
                };
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return Err(format!(
                        "Every item in {name:?} must be a non-empty string."
                    ));
                }
                out.push(trimmed.to_owned());
            }
            Ok(out)
        }
        Some(_) => Err(format!("The argument {name:?} must be a list of strings.")),
    }
}

fn parse_resume_mode(raw: &str) -> Result<ResumeMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "here" => Ok(ResumeMode::Here),
        "pick_up" | "pick-up" => Ok(ResumeMode::PickUp),
        _ => Err(format!(
            "Invalid resume mode {raw:?}. Use \"here\" or \"pick_up\"."
        )),
    }
}

fn parse_marker_kind(raw: &str) -> Result<StudioMarkerKind, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "user" => Ok(StudioMarkerKind::User),
        "mistake" => Ok(StudioMarkerKind::Mistake),
        _ => Err(format!(
            "Invalid marker kind {raw:?}. Use \"user\" or \"mistake\"."
        )),
    }
}

/// Parses a non-negative time as seconds from a number or `"hh:mm:ss.mmm"` / `"mm:ss.mmm"` / `"ss.mmm"`.
pub(crate) fn parse_time_secs(raw: &J, field: &str) -> Result<f64, String> {
    let invalid = || {
        format!(
            "The argument {field:?} must be non-negative seconds (for example 12.5) or \
             \"hh:mm:ss.mmm\"."
        )
    };
    match raw {
        J::Number(n) => n
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(invalid),
        J::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(invalid());
            }
            if !trimmed.contains(':') {
                return trimmed
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or_else(invalid);
            }
            let parts: Vec<&str> = trimmed.split(':').collect();
            match parts.as_slice() {
                [mm, ss] => {
                    let m = mm.parse::<u64>().map_err(|_| invalid())?;
                    let s = ss
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite() && (0.0..60.0).contains(v))
                        .ok_or_else(invalid)?;
                    Ok((m as f64) * 60.0 + s)
                }
                [hh, mm, ss] => {
                    let h = hh.parse::<u64>().map_err(|_| invalid())?;
                    let m = mm
                        .parse::<u64>()
                        .ok()
                        .filter(|v| *v < 60)
                        .ok_or_else(invalid)?;
                    let s = ss
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite() && (0.0..60.0).contains(v))
                        .ok_or_else(invalid)?;
                    Ok((h as f64) * 3600.0 + (m as f64) * 60.0 + s)
                }
                _ => Err(invalid()),
            }
        }
        _ => Err(invalid()),
    }
}

fn secs_to_frame(secs: f64, rate: u32) -> u64 {
    let frames = (secs * f64::from(rate)).round();
    if !frames.is_finite() || frames <= 0.0 {
        0
    } else {
        frames as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "nv-mcp-studio-unit-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn parses_seconds_and_hms_timestamps() {
        assert_eq!(parse_time_secs(&json!(12.5), "at").unwrap(), 12.5);
        assert_eq!(parse_time_secs(&json!(0), "at").unwrap(), 0.0);
        assert_eq!(parse_time_secs(&json!("42.25"), "at").unwrap(), 42.25);
        assert_eq!(parse_time_secs(&json!("01:30.5"), "at").unwrap(), 90.5);
        assert_eq!(
            parse_time_secs(&json!("01:02:03.250"), "at").unwrap(),
            3723.25
        );
        assert!(parse_time_secs(&json!(-1.0), "at").is_err());
        assert!(parse_time_secs(&json!("01:70:00"), "at").is_err());
        assert!(parse_time_secs(&json!(""), "at").is_err());
        assert!(parse_time_secs(&json!(true), "at").is_err());
        assert_eq!(secs_to_frame(1.5, 48_000), 72_000);
    }

    #[test]
    fn transmitter_config_defaults_preserves_other_keys_and_refuses_corrupt_toml() {
        let dir = temp_dir("app-toml");
        let path = dir.join("norse-voice").join("app.toml");

        assert_eq!(load_transmitter_messages(&path), (true, true, None));

        // Seed another key before toggling.
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "other_setting = \"keep-me\"\n").unwrap();

        let was = save_transmitter_messages(&path, false).unwrap();
        assert!(was);
        assert_eq!(load_transmitter_messages(&path), (false, false, None));
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("other_setting = \"keep-me\""), "{content}");
        assert!(
            content.contains("transmitter_messages = false"),
            "{content}"
        );

        let was = save_transmitter_messages(&path, true).unwrap();
        assert!(!was);
        assert_eq!(load_transmitter_messages(&path), (true, false, None));

        // No temporary files remain after atomic renames.
        let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, ["app.toml"]);

        // Corrupt TOML is never overwritten on write.
        fs::write(&path, "transmitter_messages = [broken\n").unwrap();
        let err = save_transmitter_messages(&path, false).unwrap_err();
        assert!(err.contains("left untouched"), "{err}");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "transmitter_messages = [broken\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_mode_and_marker_kind_parse_variants() {
        assert_eq!(parse_resume_mode("here").unwrap(), ResumeMode::Here);
        assert_eq!(parse_resume_mode("pick_up").unwrap(), ResumeMode::PickUp);
        assert_eq!(parse_resume_mode("PICK-UP").unwrap(), ResumeMode::PickUp);
        assert!(parse_resume_mode("auto").is_err());

        assert_eq!(parse_marker_kind("user").unwrap(), StudioMarkerKind::User);
        assert_eq!(
            parse_marker_kind("MISTAKE").unwrap(),
            StudioMarkerKind::Mistake
        );
        assert!(parse_marker_kind("pause").is_err());
    }
}
