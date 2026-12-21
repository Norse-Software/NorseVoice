//! `norse-voice-mcp`: an MCP server over stdio for Norse Voice (D6, D17).
//!
//! An AI assistant (Claude Code or any other MCP client) starts this program and speaks MCP on its
//! stdin and stdout. There is no network transport, ever; the one request it can make is the daily
//! update check, and only when the person turned that on ([`update`]). The server is a client of the service
//! `norse-voiced` (D3) like the app and the CLI are: it talks to it only through [`nv_ipc::Client`]
//! with the client name `"mcp"`, one short connection per tool call. All the service's own safety
//! (verified writes, blocked commands, read-back, in-app confirmation for starting/resuming
//! recordings) applies; on top of it this crate enforces the limits for AI clients in [`limits`].
//!
//! Nothing here can touch firmware: the protocol has no such request. Recording start and resume
//! requests always queue a pending confirmation in the app/tray and never start or resume audio
//! capture directly (D17.10, D17.29).
//!
//! Stdout carries the protocol only; anything else goes to stderr.

mod chapters;
mod cleanup;
mod edits;
mod export_tools;
mod hits;
pub mod limits;
mod mixer;
mod processing;
mod script;
mod soundboard;
mod studio;
mod tools;
mod update;
mod voice_fx;
mod voice_fx_apply;

use nv_ipc::Experimental;
use rmcp::ErrorData;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub use tools::{tool_list, tool_list_for};
pub use update::Updates;

/// The client name this server gives in the protocol handshake.
pub const CLIENT_NAME: &str = "mcp";

/// What the assistant is told when it connects. `{apply}` is where [`INSTRUCTIONS_FX_APPLY`] goes.
const INSTRUCTIONS: &str = "Norse Voice controls USB microphones (RØDE PodMic USB, NT-USB+, Wireless \
Micro) \
and the Recording Studio on this Linux computer through its service norse-voiced. Start with \
list_devices (and list_audio_sources for all PipeWire microphones), then get_device_state to see \
each setting's id, range, choices, current value and whether it may be changed. Make small changes \
and tell the person what you changed: numbers move at most 6 dB (or 10 % of their range) per call, \
and at most 5 changes per second are allowed. Saved profiles can be applied, and the current \
settings can be saved under a new name; overwriting a profile is only done by the person in the \
app. check_for_updates tells whether there is a newer Norse Voice; only the person installs it. \
In Recording Studio, record_request_start and record_request_resume always return a pending \
request that the person must confirm in the app, while record_pause, record_stop, and markers \
take effect immediately. For the real-time studio mixer, start with mixer_get and mixer_meters; \
mixer_set, mixer_set_many, mixer_block, mixer_preset, mixer_levels, mixer_ab, mixer_copy_ab, and mixer_undo \
respect small steps, rate limits, PodMic USB hardware rules, and the recording lock, and \
save_voice_preset saves a channel strip or explicit values under a new name. Takes, waveforms, \
and non-destructive edits use list_takes, get_take, get_waveform, edit_history, cut, restore_cut, \
split_part, rename_part, silence_range, shift_track, edit_batch (at most 200 ops as one undo \
step), remove_marker, and undo_assistant_edit. Clean-up, loudness, and voice-matching tools \
(find_silences, tighten_pauses, find_breaths, reduce_breaths, find_pops, fix_pops, find_clicks, \
fill_room_tone, measure_loudness, check_target, match_voice, analyse_start, analyse_status, \
analyse_cancel) \
support read-only previews and background jobs, and keep mouth clicks marker-only. Teleprompter \
tools (load_script, get_script, prompter_status, prompter_set, prompter_prev_line, \
list_line_takes, choose_line_take, cut_unused_takes) manage scripts, speed/line navigation, and per-line takes. \
Export uses list_export_presets, export_take (only to the take's Export/ folder or a folder \
previously approved by the person, never overwriting), export_status, and export_cancel. Soundboard \
tools (soundboard_list, soundboard_status, soundboard_create_bank, soundboard_configure_pad, \
soundboard_play, soundboard_stop, soundboard_stop_all, soundboard_set_level, soundboard_undo) \
inspect and control the soundboard (remove_soundboard_hit and restore_soundboard_hit take a pad \
played by mistake out of a stopped take's mix as a new, non-destructive version, or put it back): clips must be non-hidden files inside $HOME (<= 50 MB, <= 15 \
min), playback starts are capped at 2/sec and blocked while recording or virtual-source streaming \
unless enabled in Norse Voice, gain changes step at most 6 dB, and soundboard_stop / \
soundboard_stop_all are always allowed. Processing tools (enhance_take, transcribe_take, \
processing_status, cancel_processing, get_transcript, find_fillers, cut_words) run Enhance and \
transcription on this computer without a confirmation, but only on existing finished takes with \
downloaded models and one job at a time; Enhance makes a new version and never changes the \
original{apply}, find_fillers scans transcript.json for hesitation words and voiced gaps, and cut_words \
cuts up to 50 contiguous word ranges per call as one undo step labeled \"Assistant\" (respecting \
the recording lock). Models are listed with list_models and downloaded only by id from that fixed \
list with download_model (shown in the app with Cancel); cancel_model_download stops your own \
download.";

/// What [`instructions`] adds in the text while voice effects are switched on (D17.58).
const INSTRUCTIONS_FX_APPLY: &str =
    " (voice_fx_apply does the same with a voice effect, from the raw tracks)";

/// What [`instructions`] adds at the end while voice effects are switched on (D17.58).
const INSTRUCTIONS_FX: &str = " Voice effect tools (voice_fx_get, voice_fx_list, voice_fx_set, voice_fx_off, \
voice_fx_save_preset) read and change the effect on a mixer channel: choosing an effect does not \
switch it on (on=true does), an effect adds a fixed 25 ms while on, and Disguise-type effects \
make a voice harder to recognise but are not a privacy tool. Switching on or changing is refused \
while recording and, while Norse Voice Mix is on, unless the person allowed \"Allow the assistant \
to change voice effects live\"; voice_fx_off always works, and deleting saved effects, replacing \
them and resetting the safety fuse are only done by the person.";

/// What the assistant is told when it connects, with voice effects only when they are switched on.
fn instructions(experimental: Experimental) -> String {
    let (apply, end) = if experimental.voice_fx {
        (INSTRUCTIONS_FX_APPLY, INSTRUCTIONS_FX)
    } else {
        ("", "")
    };
    format!("{}{end}", INSTRUCTIONS.replace("{apply}", apply))
}

/// The MCP server. Cheap to clone; clones share the rate limit.
#[derive(Clone)]
pub struct NorseVoiceMcp {
    inner: Arc<Inner>,
}

struct Inner {
    /// The service's socket, or `None` for the standard one ([`nv_ipc::socket_path`]).
    socket: Option<PathBuf>,
    /// Override for `$XDG_CONFIG_HOME/norse-voice/app.toml` (used in tests).
    app_config: Option<PathBuf>,
    /// Override for `$HOME` when validating script paths (used in tests).
    home_dir: Option<PathBuf>,
    /// Override for where updates are looked up (used in tests).
    updates: Option<Updates>,
    limiter: Mutex<limits::RateLimiter>,
    soundboard_play_limiter: Mutex<limits::RateLimiter>,
}

impl NorseVoiceMcp {
    /// A server that talks to the service at `socket`, or at the standard socket when `None`.
    pub fn new(socket: Option<PathBuf>) -> Self {
        Self::with_app_config(socket, None)
    }

    /// A server with an explicit `app.toml` path override (for isolated tests).
    pub fn with_app_config(socket: Option<PathBuf>, app_config: Option<PathBuf>) -> Self {
        NorseVoiceMcp {
            inner: Arc::new(Inner {
                socket,
                app_config,
                home_dir: None,
                updates: None,
                limiter: Mutex::new(limits::RateLimiter::default()),
                soundboard_play_limiter: Mutex::new(limits::new_soundboard_play_limiter()),
            }),
        }
    }

    /// A server with an explicit `$HOME` override (for isolated script path tests).
    pub fn with_home_dir(socket: Option<PathBuf>, home_dir: PathBuf) -> Self {
        NorseVoiceMcp {
            inner: Arc::new(Inner {
                socket,
                app_config: None,
                home_dir: Some(home_dir),
                updates: None,
                limiter: Mutex::new(limits::RateLimiter::default()),
                soundboard_play_limiter: Mutex::new(limits::new_soundboard_play_limiter()),
            }),
        }
    }

    /// A server that looks up updates in another place (for isolated tests).
    pub fn with_updates(updates: Updates) -> Self {
        NorseVoiceMcp {
            inner: Arc::new(Inner {
                socket: None,
                app_config: None,
                home_dir: None,
                updates: Some(updates),
                limiter: Mutex::new(limits::RateLimiter::default()),
                soundboard_play_limiter: Mutex::new(limits::new_soundboard_play_limiter()),
            }),
        }
    }

    /// Runs one tool call to the end. Blocks (it talks to the service over a Unix socket); the
    /// MCP handler runs it on a blocking thread. Every failure is a tool error whose text says
    /// what happened, why, and what to do next.
    pub fn call_tool_blocking(
        &self,
        name: &str,
        arguments: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> CallToolResult {
        tools::call(self, name, arguments)
    }

    fn updates(&self) -> Updates {
        self.inner.updates.clone().unwrap_or_else(Updates::standard)
    }

    /// What the running service has switched on (D17.58). Nothing when it does not answer.
    pub fn experimental(&self) -> Experimental {
        tools::open_client(self).map_or_else(|_| Default::default(), |c| c.experimental())
    }

    fn socket(&self) -> Option<&std::path::Path> {
        self.inner.socket.as_deref()
    }

    fn app_config(&self) -> Option<&std::path::Path> {
        self.inner.app_config.as_deref()
    }

    fn home_dir(&self) -> Option<&std::path::Path> {
        self.inner.home_dir.as_deref()
    }

    /// Takes one write from the rate limit, or returns the refusal text.
    fn take_write(&self) -> Result<(), String> {
        let mut limiter = self
            .inner
            .limiter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        limiter
            .try_acquire(std::time::Instant::now())
            .map_err(limits::rate_limited_text)
    }

    /// Takes one soundboard playback start from the dedicated 2/sec rate limit.
    fn take_soundboard_play(&self) -> Result<(), String> {
        let mut limiter = self
            .inner
            .soundboard_play_limiter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        limiter
            .try_acquire(std::time::Instant::now())
            .map_err(limits::soundboard_play_rate_limited_text)
    }
}

impl ServerHandler for NorseVoiceMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "norse-voice-mcp",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(instructions(self.experimental()))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        // Asks the service what is switched on (D17.58), off the async threads.
        let this = self.clone();
        let experimental = tokio::task::spawn_blocking(move || this.experimental())
            .await
            .unwrap_or_default();
        Ok(ListToolsResult::with_all_items(tool_list_for(experimental)))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        // Only a voice effect tool depends on the service, so only it asks.
        if tools::is_voice_fx(name) && !self.experimental().voice_fx {
            return None;
        }
        tool_list().into_iter().find(|t| t.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let this = self.clone();
        let name = request.name.to_string();
        let args = request.arguments;
        match tokio::task::spawn_blocking(move || this.call_tool_blocking(&name, args.as_ref()))
            .await
        {
            Ok(result) => Ok(result.into()),
            Err(e) => {
                eprintln!("norse-voice-mcp: a tool call failed inside the server: {e}");
                Ok(tools::error_result(
                    "The tool stopped because of an error inside norse-voice-mcp. Nothing more \
                     is known about what was changed; call get_device_state or studio_status to \
                     check, and report the problem if it happens again.",
                )
                .into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_instructions_mention_voice_effects_only_when_they_are_on() {
        let on = instructions(Experimental { voice_fx: true });
        let off = instructions(Experimental::default());
        assert!(on.contains("the original (voice_fx_apply does the same"));
        assert!(on.contains("voice_fx_off always works"));
        for t in [&on, &off] {
            assert!(!t.contains('{') && !t.contains("  "), "{t}");
            assert!(t.contains("find_fillers scans") && t.contains("your own download."));
        }
        let low = off.to_lowercase();
        assert!(
            !low.contains("voice_fx") && !low.contains("effect tool"),
            "{off}"
        );
        assert!(off.ends_with("download."));
        assert!(on.starts_with(off.split(", find_fillers").next().unwrap()));
    }
}
