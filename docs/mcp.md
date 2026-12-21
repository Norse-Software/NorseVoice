# MCP: Norse Voice for Assistants (D6)

`norse-voice-mcp` is an MCP (Model Context Protocol) server that lets an assistant, such as
Claude Code, inspect and adjust your microphones through Norse Voice. It speaks MCP over stdin and
stdout, **never over the network** (the one request it can make is the daily update check, when you
turned that on), and is a regular client of the `norse-voiced` service (D3), just
like the app and `norse-voice-ctl`. It uses only `nv-ipc` with the client name `mcp`.

All safety rules in the service apply (verified writes only, the RustGuard sentinel, read-back
verification, blocked commands). In addition, the MCP server enforces its own limits for assistant clients;
see below.

## Tools

### Devices, profiles, audio, and transmitter notifications

| Tool | Arguments | Status | What it does |
|---|---|---|---|
| `list_devices` | `–` | active | Lists the devices: id, name, model, simulated or real, capabilities currently allowed, the profile last applied, for a device that cannot be controlled: why and what the person can do (`not_controllable_because`), and for an NT-USB+ the state of its kept settings (`kept_settings`) |
| `get_device_state` | `device` | active | All settings on one device: id, label, capability, kind (on/off, number with min/max/step/unit, choice with names), current value, whether it is writable (`writable`), verification status, and maximum change per call |
| `set_setting` | `device`, `param`, `value` | active | Changes one setting. The value is `true`/`false`, a number (including `"44 dB"`), or the name of a choice (`"Split"`). Refused while a recording is running (counting in, recording or paused) |
| `mute` | `device`, `on` | active | Mutes (`true`) or unmutes (`false`) the microphone. Refused while a recording is running. A PodMic USB is muted only with its wheel: its mute is shown (read once a second) but never written, and the tool says so |
| `get_kept_settings` | `device` | active | For a microphone that forgets its settings when unplugged (NT-USB+): what Norse Voice did with the settings it keeps for it the last time it connected (`adopted`, `applied`, `failed` or `conflict`), and in a conflict each differing setting (`norse_voice`, `on_microphone`) and the two choices. Only the person chooses; there is no tool for it |
| `list_profiles` | `–` | active | Saved profiles, which model each is for, and whether it is the default for that model |
| `apply_profile` | `device`, `name` | active | Applies a saved profile; settings that are refused are skipped and listed with a reason. If only some settings could be applied, the profile shows as edited in the app; if none could, the call fails and the device keeps its settings. Refused while a recording is running |
| `save_profile` | `device`, `name` | active | Saves the current settings as a **new** profile |
| `list_audio_sources` | `–` | active | Lists available PipeWire audio sources (`id`, `pw_id`, `name`, `description`, `serial`, `channels`, plus `device` when a known microphone is connected). Starts a short-lived engine probe and closes it immediately |
| `get_audio_status` | `–` | active | Reads the state of the audio engine (`running`, `available`, `reason`, `backend`, `pipewire_version`, `rate`, `nodes`, `output`, `crashes`, `monitors`, `playback`) without starting it |
| `read_meters` | `source?`, `device?` (alias for `source`), `points?`, `samples?` (1–30), `duration_ms?` (50–3000), `seconds?` (1–30) | active | Reads a short sample of meter values (`peak_db`, `max_peak_db`, `rms_db`, `lufs_m`, `lufs_s`, `clip`) from one source (`device` or `"pw:<node.name>"`) and closes the meter stream immediately so no lease is left open; without `source`, reads the channel strips in the studio mixer (`seconds?`, 1–30) |
| `get_transmitter_notifications` | `–` | active | Reads whether desktop notifications when a supported microphone or a wireless transmitter connects or disconnects (`transmitter_messages` in `app.toml`) are enabled (on by default) |
| `set_transmitter_notifications` | `on` (`true` \| `false`) | active | Turns the notifications about microphones and transmitters on or off in `app.toml` (counts as one write; the app and tray reload the change automatically) |
| `get_voice_mix` | `–` | active | Reads "Make the mix available to other programs" (D17.54): `on`, `active` (the PipeWire source `norse_voice.mix` exists), `node`, `description` ("Norse Voice Mix"), `devices` (the microphones in it; empty gives silence), `error`, `underruns`, `dropped` and a `note`. Starts nothing |
| `set_voice_mix` | `on` (`true` \| `false`) | active | Turns the Norse Voice Mix source on or off (remembered across restarts). While on, the service keeps every connected microphone open (it is in use even with the app closed) and publishes the studio mix (processed voices, soundboard, mix fader and limiter, as in `Mix.wav`) as the PipeWire source "Norse Voice Mix" that the person picks in OBS, Discord or Audacity. The system's default microphone is never changed. `on: false` always works. While on, `soundboard_play` needs "Allow the assistant to trigger soundboard clips". Counts as one write |
| `check_for_updates` | `–` | active | Reads whether there is a newer version (D17.59): `current`, `latest`, `update_available`, `release_page`, `installed_as`, `can_install`, `automatic_checks` (`null`: not answered yet), `checked_seconds_ago`, and for a new version `notes`. Makes the one check of the day only when the person turned automatic checks on; otherwise it answers from the last check, without any request. No tool installs an update or changes that setting. See [UPDATES.md](UPDATES.md) |

Errors are returned as tool errors with text explaining what happened, why, and what the assistant
can do instead. There are no tools that can touch firmware, flash, or factory reset, and the protocol
has no such requests.

## Recording Studio: tools

The tools below describe the studio interface (see our design notes §8).
All tools in the studio — recording and transport, the real-time mixer, takes, analysis and
non-destructive editing, teleprompter, and export — are **active** through the `norse-voiced`
service.

Names follow the same pattern as above. Time can be given in seconds (a number) or as `"mm:ss.mmm"`
/ `"hh:mm:ss.mmm"`, and responses include both seconds and sample frames. Write calls for editing
support `expect_version` to prevent conflicts if the person is editing in the app at the same time.

### Recording and status

| Tool | Arguments | Status | What it does |
|---|---|---|---|
| `studio_status` | `–` | active | Reads studio state (`idle`, `count-in`, `recording`, `paused`, `stopped`), active or latest take, position in seconds and sample frames, pause duration and reason (`paused_by`, `auto_pause`), `stopped_by`, `count_in_left_secs`, remaining disk space in hours, seconds of sound lost because the disk or the computer could not keep up (`sound_lost_secs`, `null` when none; the take has silence and a `dropout` marker there), active sources, transmitter status, LUFS for the take, `allow_agent_mixer_during_recording`, teleprompter Follow-voice state (`following_state`, `lagging`, `follow_on_cpu`, `follow_note`), and pending requests (`pending`) |
| `record_request_start` | `name?`, `sources?`, `count_in_secs?` (0–10) | active | Creates a request to start recording and returns `pending`; must be confirmed by the person in the app (never starts automatically; counts as one write) |
| `record_pause` | `reason?` | active | Pauses an ongoing recording immediately marked `paused_by: "assistant"` (counts as one write, no confirmation needed) |
| `record_request_resume` | `mode?` (`here` \| `pick_up` \| `pick-up`), `pick_up_from?`, `pick_up_from_frame?`, `preroll_secs?` (0–10) | active | Creates a request to resume after a pause and returns `pending`; `pick_up` requires `pick_up_from` or `pick_up_from_frame`; must be confirmed in the app (never resumes automatically; counts as one write) |
| `record_stop` | `–` | active | Cleanly stops an ongoing or paused recording and closes the files immediately (no confirmation needed; counts as one write) |
| `record_marker` | `label?`, `kind?` (`user` \| `mistake`) | active | Places a marker at the record head while recording or paused, tagged with `by: "assistant"` (counts as one write) |

### Mixer (real-time)

| Tool | Arguments | Status | What it does |
|---|---|---|---|
| `mixer_get` | `–` | active | Reads all channel strips (`channels`: active A/B slot, voice preset, fader, pan, mute, solo, `software_processing_allowed`, `latency_ms`, `one_voice`: true for a wireless receiver in Merged mode, where the strip shapes both transmitters and the mix holds the voice once; in Split the receiver has two channels, `<device>/tx1` and `<device>/tx2`), the mix bus (`mix_params`, `mix_fader_db`), `allow_agent_during_recording`, `can_undo`/`can_redo`, and `nv-dsp` metadata for each parameter (`id`, `stage`, `key`, `label`, `unit`, `min`, `max`, `step`, `default`, `scale`, `stepped`, `simple`, `value`, `writable`, `max_step_per_call`) |
| `mixer_meters` | `seconds?` (1–30) | active | Reads the studio mixer meters per channel and for `"mix"` (equivalent to `read_meters` without `source`). Each channel has `peak_db`, `rms_db`, `lufs_m`, `lufs_s` and gain reduction per processing block. While a take with a Mix track is recording, the `"mix"` entry is measured by the audio engine on what it writes to `Mix.wav`, with pan, soundboard, mix fader and mix limiter included (`"estimated": false`). It then also has `lufs_i` (the integrated loudness of the take's mix so far) and `mix_limiter_db` (the gain reduction of the limiter on `Mix.wav`). At other times the `"mix"` entry is an estimate from the loudest audible channel and the faders (`"estimated": true`, `lufs_i` is `null`), and its `mix_limiter_db` is the limiter on what you hear. `noise_floor_db` and `voice_activity_pct` are always `null` because they are not measured live. With `seconds` (1–30) the answer sums up the last N seconds: highest peak, energy average of RMS and LUFS, and deepest gain reduction. The service keeps this window only while it is asked for, from the first call with `seconds` until a minute after the last one, so the first call returns the latest values |
| `mixer_set` | `channel`, `block?`, `param`, `value` | active | Changes one mixer parameter in small steps based on `nv-dsp` metadata (at most 6 dB for `dB`/`dBFS`, or 10% of the range for other continuous units, never less than one step). `block?` is optional when `param` already uses `<stage>.<key>` (e.g., `"voice-eq.presence"` or `"mix-limiter.ceiling"` on `channel: "mix"`) or an unambiguous key name. Counts as one write, is blocked during recording/pause by default, and becomes one undo step |
| `mixer_set_many` | `channel`, `params`, `label?` | active | Changes multiple mixer parameters on one channel (or `"mix"`) together as **one** undo step labeled "Assistant" (or the given `label`). Pre-checks step limits (±6 dB or 10%), the PodMic USB lock (D17.6), and the recording lock for all fields before anything is changed (counts as one write) |
| `mixer_block` | `channel`, `block`, `on` (`true` \| `false`) | active | Enables or bypasses a chain block (`high-pass`, `pop-guard`, `noise-reduction`, `gate`, `compressor`, `de-esser`, `voice-eq`, `body`, `shine`, or `mix-limiter` on `"mix"`) (`trim` cannot be turned off; set `trim.gain` to `0`). Counts as one write, follows the recording lock, and becomes one undo step |
| `mixer_preset` | `channel`, `name` | active | Applies a built-in or custom voice preset (`id` or `name`) to the channel strip and updates the mix limiter ceiling to the preset's loudness target. Counts as one write. Built-in presets have fixed, safe values and skip the step limit; a saved (custom) preset is held to the step limit for every value it changes (and the mix limiter ceiling), and is refused if it would move a value further: the person can apply it in Norse Voice, or the assistant can move the values in steps with `mixer_set`. Follows the recording lock, and becomes one undo step; refused on PodMic USB (D17.6) |
| `list_voice_presets` | `–` | active | Lists built-in (`off` + 8 voice presets) and custom voice presets with `id`, `name`, `description`, `built_in`, loudness target (`loudness_target`), and all parameter values (`values`) |
| `save_voice_preset` | `channel?`, `name`, `values?` | active | Saves the channel strip's current settings or given `values` (`[{ block?, param, value }]`) as a **new** custom voice preset (`create_only: true`; at least one of `channel` or `values` must be provided). Existing names are refused; overwriting, renaming, and deleting are only done in the app (counts as one write) |
| `mixer_ab` | `channel`, `slot` (`a` \| `b`) | active | Switches the channel strip between comparison slots A and B. Counts as one write, follows the recording lock, and becomes one undo step |
| `mixer_levels` | `channel`, `fader_db?` (−60 to 12), `pan?` (−1 to 1), `mute?`, `solo?` | active | Moves the fader, pan, mute or solo of one channel, or the fader of `"mix"`; leave out `fader_db` to keep the level (0 is unity gain). Changes the recorded mix only: each channel's own track is always recorded as it is. At most 6 dB per call, and pan moves by at most 0.5 per call; one undo step, one write, and the recording lock applies |
| `mixer_copy_ab` | `channel`, `from` (`a` \| `b`) | active | Copies all channel settings from slot `from` (`a` or `b`) to the other slot as **one** undo step. Follows the recording lock and the PodMic USB lock (D17.6; counts as one write) |
| `mixer_undo` | `–` | active | Undoes the assistant's latest mixer change if it is at the top of the mixer history (counts as one write; follows the recording lock) |
| `match_voice` | `take`, `reference_take` | active | Analyzes and suggests Voice EQ and level (`Trim`) to match a reference take (read-only; apply step-by-step with `mixer_set`) |

### Takes, analysis, and non-destructive editing

| Tool | Arguments | Status | What it does |
|---|---|---|---|
| `list_takes` | `–` | active | Lists recordings/takes in the recordings folder with id, name, date, raw and edited duration, tracks, and state (`recording`, `complete`, `recovered`) |
| `get_take` | `take` | active | Reads tracks, markers, pauses, parts, where the script's headings start (`script_parts`), lines and takes, cuts, silences, track offsets, edit list version, room tone status (`room_tone`), speech during the count-in (`early_speech`: the cut's `cut_id` and when the speech starts; ask the person, then `restore_cut` keeps it), level changes (`edits.gains`: `id`, `track`, `from`/`to` in frames and seconds, `gain_db`, `fade_ms` and `why`, from Reduce breaths and Fix pops), and duration before and after edits |
| `get_waveform` | `take`, `track`, `from?` / `from_frame?`, `to?` / `to_frame?`, `points?` (≤ 2,000) | active | Reads `min`/`max`/`rms` per point from the peak pyramid (default 200 points). If a take's overview is missing, was cut off by a crash, or is shorter than its audio, the service rebuilds it once in the background. Until it is ready, ranges longer than about 22 s return no bins with `"rebuilding": true` and a note; ask again in a few seconds. Shorter ranges are read from the audio meanwhile. While the take is being recorded it is never rebuilt: the answer has `"growing": true`, and the newest second may have no bins yet |
| `edit_history` | `take` | active | Reads the edit history (steps with id, author `you`/`assistant`, label, timestamp, and change count) and current edit list state |
| `find_silences` | `take`, `min_s?`, `threshold_db?` | active | Lists silent sections with time, duration, and level (read-only) |
| `find_breaths` | `take`, `from?` / `from_frame?`, `to?` / `to_frame?` | active | Finds breaths between speech with time and strength (read-only) |
| `find_pops` | `take`, `from?` / `from_frame?`, `to?` / `to_frame?` | active | Finds plosives (p-sounds) with time and strength (read-only) |
| `find_clicks` | `take`, `from?` / `from_frame?`, `to?` / `to_frame?` | active | Finds mouth clicks with time and strength (read-only; **detections/markers only** — never modifies audio automatically, use `add_marker` to mark them on the timeline) |
| `measure_loudness` | `take`, `from?` / `from_frame?`, `to?` / `to_frame?`, `edited?` | active | Measures LUFS (`I`, `S`-max, `M`-max), LRA, true peak (dBTP), RMS, and noise floor (read-only) |
| `check_target` | `take`, `target` (`youtube-voice` \| `youtube` \| `podcast` \| `acx` \| `ebu-r128`), `edited?` | active | Checks the take against platform targets with measured values, requirements, and pass/fail (read-only) |
| `add_marker` | `take`, `at?` / `at_frame?`, `label?`, `kind?` (`user` \| `mistake`) | active | Adds a marker to a finished take at a given time or exact sample frame (`at_frame`), tagged with `by: "assistant"` (counts as one write) |
| `remove_marker` | `take`, `id` | active | Removes a marker in a finished take (counts as one write; blocked during recording/pause) |
| `cut` | `take`, `from` / `from_frame`, `to` / `to_frame`, `why?`, `expect_version?` | active | Cuts a time range across all tracks non-destructively as one undo step (counts as one write; raw files are never modified) |
| `cut_before_playhead` | `take`, `at` / `at_frame`, `why?`, `expect_version?` | active | Non-destructively cuts from the start of the take up to the given position (`[0, at)`) across all tracks as one undo step (counts as one write; raw files are never modified) |
| `cut_after_playhead` | `take`, `at` / `at_frame`, `why?`, `expect_version?` | active | Non-destructively cuts from the given position to the end of the take (`[at, end)`) across all tracks as one undo step (counts as one write; raw files are never modified) |
| `split_at` | `take`, `at` / `at_frame`, `expect_version?` | active | Sets a split point on every track at one position, like a blade in a video editor, as one undo step (counts as one write). Split points are markers with kind `split` in `get_take`; nothing is cut |
| `delete_piece` | `take`, `at` / `at_frame`, `expect_version?` | active | Deletes the piece between the split points around a position (the take's start and end count as split points) across all tracks; in Edited the gap closes (ripple delete). One undo step, counts as one write, raw files never modified. Needs at least one split point |
| `clear_take` | `take`, `expect_version?` | active | Clears a whole stopped take: cuts everything in Edited as one undo step, like "Clear everything" in the app. Nothing is deleted from disk; the take itself stays (the assistant cannot delete takes) |
| `restore_cut` | `take`, `id` or `from`..`to` / `from_frame`..`to_frame`, `expect_version?` | active | Restores a previous cut by id or time range as one undo step (counts as one write) |
| `split_part` | `take`, `at` / `at_frame`, `name?`, `expect_version?` | active | Splits into a new named part at the given time as one undo step (counts as one write) |
| `rename_part` | `take`, `at` / `at_frame` / `id`, `name`, `expect_version?` | active | Renames an existing part as one undo step (counts as one write) |
| `rename_take` | `take`, `name` | active | Gives a take a new display name (1 to 120 characters). Non-destructive: only the name in `take.toml` changes; the take id (its folder), the audio files and the edits stay. Refused for the take being recorded (counts as one write) |
| `list_chapters` | `take` | active | Lists chapters in raw and edited playback coordinates alongside YouTube-ready timestamps (read-only). `readings` lists each chapter in play order with every reading of it (the first and each Retake chapter), its raw time and whether it is heard (`in_use`); a chapter read again later plays in its own place |
| `add_chapter` | `take`, `at` / `at_frame`, `name?`, `from_script?`, `expect_version?` | active | Adds a named chapter boundary at the given time or frame, or with `from_script` one per heading of the script the take was recorded with, as one undo step labeled "Assistant" (counts as one write; blocked while recording) |
| `rename_chapter` | `take`, `at` / `at_frame` / `id`, `name`, `expect_version?` | active | Renames an existing chapter (or names the initial chapter at frame 0) as one undo step labeled "Assistant" (counts as one write) |
| `move_chapter` | `take`, `from` / `from_frame` / `id`, `to` / `to_frame`, `expect_version?` | active | Moves an existing non-zero chapter boundary to a new position as one undo step labeled "Assistant" (counts as one write) |
| `remove_chapter` | `take`, `at` / `at_frame` / `id`, `expect_version?` | active | Removes an existing chapter boundary as one undo step labeled "Assistant" (counts as one write) |
| `tighten_pauses` | `take`, `longer_than_s`, `to_s`, `keep_breaths?`, `preview?`, `expect_version?` | active | With `preview: true`: returns only the match list without writing; otherwise tightens pauses in the edit list as one undo step (counts as one write when writing) |
| `clean_line_gaps` | `take`, `pause_ms?` (250 to 1500, default 500), `preview?`, `skip_ids?`, `expect_version?` | active | Clean gaps between lines: on a take read with the teleprompter, the stretch between two lines (a breath, the key or mouse click of Next line, lip smacks) becomes a pause of `pause_ms` filled with the take's room tone, counted from the last word to the next; half of it before the first line and after the last. Speech is never cut. Findings: `g1`, `g2`, ... are the gaps (the stretch that becomes room tone); `u1`, ... are line changes left as is with the reason (speech runs across the change, a line without speech, a soundboard sound); `gaps-total` is the summary ("4 gaps, 3.2 s removed"). With `preview: true` nothing is written; otherwise the gaps not in `skip_ids` become cuts (`why = "line-gap"`) and room tone silences in one undoable assistant step, and room tone is captured first if the take has none. A take without teleprompter lines is refused with a plain answer. Refused while recording or paused (counts as one write when writing) |
| `reduce_breaths` | `take`, `db` (−3 to −20), `skip_ids?`, `preview?`, `expect_version?` | active | With `preview: true`: returns only the match list; otherwise lowers each breath (excluding any `skip_ids`) by `db` with soft 20 ms edges. These are non-destructive level changes in the edit list: the recording files are never changed, and studio playback and exports both use them. One undoable assistant step (counts as one write when writing) |
| `fix_pops` | `take`, `ids?`, `preview?`, `expect_version?` | active | With `preview: true`: returns only the match list; otherwise lowers each selected or detected pop by 10 dB with soft edges. These are non-destructive level changes in the edit list: the recording files are never changed, and studio playback and exports both use them. One undoable assistant step (counts as one write when writing) |
| `fill_room_tone` | `take`, `on?`, `capture_from?` / `capture_from_frame?`, `capture_only?`, `expect_version?` | active | Captures room tone (optionally without modifying the edit list when `capture_only: true`) and/or turns room-tone fill for cuts and silences on/off as one undo step (counts as one write) |
| `analyse_start` | `take`, `kind` (`silences` \| `tighten-pauses` \| `breaths` \| `reduce-breaths` \| `pops` \| `fix-pops` \| `clicks` \| `room-tone` \| `loudness` \| `check-target` \| `match-voice`), `from?`, `to?`, `from_frame?`, `to_frame?`, `min_s?`, `threshold_db?`, `longer_than_s?`, `to_s?`, `keep_breaths?`, `db?`, `skip_ids?`, `ids?`, `preview?`, `on?`, `capture_from?`, `capture_from_frame?`, `capture_only?`, `edited?`, `target?`, `reference_take?` | active | Starts an asynchronous analysis or cleanup job in the background and returns immediately with `{ job_id, fraction }`. Read-only analyses and `preview: true` never modify the edit list (`clicks` remains markers-only); mutating jobs follow the recording lock and the write rate limit (counts as one write) |
| `analyse_status` | `job` | active | Reads a background job started with `analyse_start`: `state` (`running` \| `done` \| `failed` \| `cancelled`), `fraction`, and once it has ended its findings, `applied` undo step (for a clean-up) or `error`. The service keeps the last 16 finished jobs until it restarts. Read-only: it works while recording and does not count toward the write limit |
| `analyse_cancel` | `job` | active | Cancels an ongoing background job started with `analyse_start` and waits cleanly for the worker thread to finish. The assistant can cancel only jobs it started; jobs the person started are cancelled in the app (counts as one write) |
| `silence_range` | `take`, `track`, `from` / `from_frame`, `to` / `to_frame`, `fill?` (`room-tone` \| `digital`), `expect_version?` | active | Silences a single track over a time range without shifting the shared timeline (room tone or digital silence) as one undo step (counts as one write) |
| `shift_track` | `take`, `track`, `samples` or `ms`, `expect_version?` | active | Shifts a single track by sample frames or milliseconds (positive moves later, `0` resets) relative to the other tracks as one undo step (counts as one write) |
| `choose_line_take` | `take`, `line`, `take_no`, `expect_version?` | active | Selects a take for one script line and updates cuts in the edit list as one undo step (counts as one write) |
| `choose_chapter_reading` | `take`, `chapter`, `reading`, `expect_version?` | active | Chooses which reading of a chapter is heard (1 is the first reading, later ones come from Retake chapter): the other readings are cut as `chapter-retake` and in the chosen one the latest take of each line is used, as one undo step (counts as one write; blocked while recording or paused) |
| `cut_unused_takes` | `take`, `expect_version?` | active | Cuts every take of a script line that another take was chosen over, as one undo step (counts as one write). A recording does this itself when it stops; use it for older takes |
| `edit_batch` | `take`, `ops` (≤ 200), `label`, `expect_version?` | active | Performs up to 200 edits together as **one** undo step labeled "Assistant" (D17.17; counts as one write) |
| `undo_assistant_edit` | `take`, `expect_version?` | active | Undoes the assistant's latest edit step if it is at the top of the take's history; never undoes the user's own edits (counts as one write) |

### Teleprompter

| Tool | Arguments | Status | What it does |
|---|---|---|---|
| `load_script` | `text` or `path`, `one_line_per_row?` | active | Loads a script (`.txt`/`.md`; `path` must be a non-hidden file inside your home directory). Responds with lines, parts, and estimated duration. Blocked while recording or paused (counts as one write) |
| `get_script` | `–` | active | Returns the current script with title, parts, and lines (id, part, stage directions, and pause cues) |
| `prompter_status` | `–` | active | Reads mode (`manual`, `fixed-speed`, `follow-voice`), speed (`wpm`), current line and word, take, voice activity (`voice_active`), waiting on `[pause]` (`waiting_for_manual_pause`), visibility, `missing_only`, and learned reading pace |
| `prompter_set` | `mode?` (`manual` \| `fixed-speed` \| `follow-voice`), `wpm?` (90–220), `line?`, `visible?`, `missing_only?`, `take?` | active | Sets advance mode, speed, line position, missing-lines-only queue (`missing_only`, optionally for `take`), or visibility. During active recording, only `wpm` and `visible` can be changed; when paused, `idle`, or `stopped`, all fields can be changed (counts as one write) |
| `prompter_prev_line` | `–` | active | Moves the teleprompter one step back to the previous line (also clears waiting on `[pause]`). Works while recording too, where the line is read again as a new take (only when the person asks; counts as one write) |
| `list_line_takes` | `take` | active | Lists takes per line with start/end time, duration, and whether the take is selected |
| `request_retake_chapter` | `take`, `chapter`, `count_in_secs?` (0–10) | active | Asks the person to read one chapter of a stopped take again. Like `record_request_start` it only creates a pending request the person confirms in the app; then the take is continued with the teleprompter on the chapter's first line, the recording stops by itself after its last line, and the new reading replaces the old one in the chapter's place (counts as one write) |

### Export

| Tool | Arguments | Status | What it does |
|---|---|---|---|
| `list_export_presets` | `–` | active | Lists available export presets with id, name, format, file extension, availability, and loudness target (AAC is shown only when `ffmpeg` is available) |
| `export_take` | `take`, `preset`, `what` (`mix` \| `tracks` \| `parts` \| `chapters` \| `lines`), `folder?`, `edited?`, `enhanced?`, `base_name?`, `conflict?` (`keep-both`), `split_at_pauses?`, `chapter_timestamps?`, `from_frame?`, `to_frame?`, `tracks?` (track names for `what: tracks`) | active | Starts an export job and returns the job id (including `files_planned`). Three versions: Edited (the default: the edits on the raw tracks, without Enhance), Original (`edited: false`: the raw recording, no edits and no Enhance) and Enhanced (`enhanced: true`: the edits with the Enhance version of each track that has one; refused for a take without an Enhance version, and together with `edited: false`). Exported chapter files are named `<name> - 01 Title.<ext>`; a take without chapters uses the headings of its script. `lines` makes one small file per script line of a teleprompter take (the chosen take of each, numbered as in the script, all with the same loudness gain). When `chapter_timestamps` is `true`, also writes `<name> - chapters.txt` in edited playback time; MP3 and M4A whole-take exports embed native chapter metadata. Can write only to `Export/` in the recordings folder or a folder the person has exported to in the app before; never overwrites files (`replace` is refused; collisions get ` (2)`). Blocked while the take is recording or paused (counts as one write) |
| `export_status` | `job` | active | Reads progress (`queued`, `running`, `done`, `cancelled`, `failed`), pipeline stage, created files, and measured loudness report for an export job |
| `export_cancel` | `job` | active | Cancels an ongoing export job. The assistant can cancel only jobs it started; jobs the person started are cancelled in the app (counts as one write) |

### Soundboard

| Tool | Arguments | Status | What it does |
|---|---|---|---|
| `soundboard_list` | `bank_id?` | active | Lists soundboard banks (or one bank with `bank_id`), pads (id, label, slot, play mode, trim, fade, gain, routing, LUFS normalization, whether currently playing), and current soundboard status (read-only) |
| `soundboard_status` | `–` | active | Reads live soundboard state: master fader (`gain_db`), `mute`, `duck`, global `cue_only`, `send_to_virtual_source`, `virtual_source_active`, `allow_agent_soundboard`, `surface_open`, `lease_active`, `recording_soundboard`, RustGuard availability, active bank, and currently playing pads (read-only) |
| `list_soundboard_hits` | `take` | active | Lists the soundboard pads heard while a take was recorded (`[[soundboard_hit]]` in `take.toml`): pad id, bank, label, start and end in seconds and raw frames, who played it (`you` or `assistant`), its number (`hit`, from 1) and whether it is taken out of the mix (`removed`). Cue-only pads are not listed. The app shows the same hits as named blocks on the take's Soundboard track (read-only) |
| `remove_soundboard_hit` | `take`, `hits` (hit numbers from `list_soundboard_hits`, from 1) | active | Takes soundboard sounds that were played by mistake out of a stopped take's mix. Non-destructive: `Mix.wav` and `Soundboard.wav` stay as recorded; Norse Voice makes a new version of the mix (and of the Soundboard track) without the hits and uses it for playback and the Edited and Enhanced exports. The hits stay listed with `removed: true` and are marked in `take.toml`. The answer says how each hit was taken out (see "Remove from mix" below). Needs the take's Soundboard track. Blocked while recording or paused (also refused by the service for the assistant); counts as one write |
| `restore_soundboard_hit` | `take`, `hits` (hit numbers from `list_soundboard_hits`, from 1) | active | Puts removed hits back into the take's mix as a new version; with no hits removed, the recording itself is used again. Blocked while recording or paused; counts as one write |
| `soundboard_create_bank` | `name`, `id?` | active | Creates a new empty soundboard bank (max 8 banks; existing id is refused; renaming and deleting are only done in the app). Counts as one write and is recorded as one undo step labeled "Assistant" |
| `soundboard_configure_pad` | `bank_id`, `pad_id`, `slot?` (0–15), `label?`, `tint?` (`neutral` \| `accent` \| `success` \| `warning` \| `danger` \| `muted`), `mode?` (`one-shot` \| `toggle` \| `hold` \| `loop`), `trim_start_ms?`, `trim_end_ms?`, `fade_in_ms?` (0–10,000), `fade_out_ms?` (0–10,000), `normalize?`, `gain_db?` (−24 to +12), `send_to_virtual_source?`, `cue_only?`, `audio_path?`, `link_only?` | active | Creates or updates one soundboard pad. `audio_path` must point to an existing, non-hidden audio file inside `$HOME` (max 50 MB and max 15 minutes); `gain_db` can change by at most ±6 dB per call (−24 to +12 dB). Counts as one write and is recorded as one undo step labeled "Assistant" |
| `soundboard_play` | `pad_id`, `bank_id?`, `cue_only?` | active | Starts playback of one pad (`cue_only: true` routes only to local headphones). Limited to at most **2 starts/s**. Blocked during active recording/pause and when the "Norse Voice Mix" virtual source is active, unless "Allow the assistant to trigger soundboard clips" is turned on in Norse Voice |
| `soundboard_stop` | `pad_id`, `fade_ms?` | active | Stops one active pad with optional fade-out (`fade_ms`). **Always allowed** (bypasses recording lock, virtual source lock, and rate limit) |
| `soundboard_stop_all` | `fade_ms?` | active | Stops all active pads with optional fade-out (`fade_ms`). **Always allowed** (bypasses recording lock, virtual source lock, and rate limit) |
| `soundboard_set_level` | `gain_db?` (−60 to +12), `mute?`, `duck?`, `cue_only?`, `send_to_virtual_source?` | active | Adjusts the soundboard master level (`gain_db` −60 to +12 dB, at most ±6 dB per call), `mute`, `duck` (turns the whole soundboard down by a fixed 12 dB; it does not follow your voice), global `cue_only`, or `send_to_virtual_source` (MCP can turn it off but never on; the person turns it on, and the service only accepts it while Norse Voice Mix is on). Blocked during recording/pause or active virtual source without "Allow the assistant to trigger soundboard clips". Counts as one write (changes are recorded as one undo step labeled "Assistant") |
| `soundboard_undo` | `–` | active | Undoes the assistant's latest change to a bank, pad, or master level in the soundboard if it is at the top of the soundboard history; never undoes the user's own changes. Blocked during recording/pause or active virtual source without "Allow the assistant to trigger soundboard clips" (counts as one write) |
| `soundboard_import_folder` | `folder`, `bank_id?`, `new_banks?`, `link_only?`, `max_files?` (1–256), `license?`, `author?`, `source_url?`, `tags?` | active | Imports every audio file in a folder (searched recursively, at most 256 files) onto free pads. The same sound (SHA-256) is added once, and a sound that is already on a pad is skipped. Fills the free pads of `bank_id` (default: the selected bank); with `new_banks: true` it makes new banks (named after the folder) for the rest, up to 8 banks. Hidden files and folders and symbolic links are skipped. `folder` must be a non-hidden folder inside `$HOME`; each file is at most 50 MB and 15 minutes, and one call looks at no more than 10,000 files and folders and copies at most 512 MB (every file it reads counts, duplicates included). `license`, `author`, `source_url` (`http` or `https`) and `tags` (up to 16) are put on every imported clip. The answer is a report: pads added, files skipped with the reason (`duplicate`, `already-on-board`, `no-room`, `too-large`, `unreadable`), files over the limit, and banks created. Held back like `soundboard_set_level` while a recording is active or the virtual source is on, unless "Allow the assistant to trigger soundboard clips" is turned on. Counts as one write and is recorded as one undo step labeled "Assistant" |
| `soundboard_library_list` | `query?`, `tag?` | active | Lists the clip library: every clip on the banks (with the pads that use it) and the files in the clips folder that no pad uses, with `license`, `author`, `source_url`, `tags` and `sha256` (the key for `soundboard_set_clip_info`). `query` searches title, author, license, tags and pad labels; `tag` keeps clips with that tag (read-only) |
| `soundboard_put_library_clip` | `sha256`, `bank_id?`, `slot?` (0–15) | active | Puts a sound from the clip library on an empty pad. The sound is found by its `sha256` (from `soundboard_library_list`) in the service's own library and keeps its `license`, `author`, `source_url` and `tags`. Goes on `slot` of `bank_id`, by default the first empty slot of the selected bank. A pad that is not empty is never replaced: a slot in use is refused. Held back like `soundboard_import_folder` while a recording is active or the virtual source is on, unless "Allow the assistant to trigger soundboard clips" is turned on. Counts as one write and is recorded as one undo step labeled "Assistant" |
| `soundboard_list_sound_recipes` | `–` | active | Lists the recipes of "Generate a sound…" (D17.44): sounds Norse Voice makes from code, with no sound files: `censor-beep`, `countdown`, `ding`, `swoosh`, `riser`, `drum-hit`, `rimshot`, `wrong-buzzer`, `correct-chime`, `laser`, `pop`, `radio-static` and `applause` (synthetic, never a real audience). Each has an `id`, `name`, `description`, its length limits in ms, the pitch range in semitones and what its brightness control does (read-only) |
| `soundboard_generate_sound` | `recipe`, `params?` (`length_ms?`, `pitch?` −12–12, `brightness?` 0–100), `bank_id?`, `slot?` (0–15), `library_only?` | active | Makes a sound from a recipe and adds it to the clip library like an imported sound: a copy in the clips folder (named by its SHA-256), measured for −18 LUFS, titled with the recipe's name, with the license `CC0, generated with Norse Voice`, the author `Norse Voice` and the tags `generated` and the recipe id. Nothing is downloaded. By default it also goes on an empty pad: `slot` of `bank_id`, else the first empty slot of the selected bank; a pad that is not empty is never replaced. With `library_only: true` it goes into the library only (then `bank_id` and `slot` must be left out). `length_ms` has per-recipe limits (see `soundboard_list_sound_recipes`); `pitch` 0 and `brightness` 50 are the recipe's own sound. The same recipe and `params` always give the same sound. The assistant cannot preview a sound; the person can listen in the app. Held back like `soundboard_import_folder` while a recording is active or the virtual source is on, unless "Allow the assistant to trigger soundboard clips" is turned on. Counts as one write; on a pad it is recorded as one undo step labeled "Assistant" |
| `soundboard_set_clip_info` | `sha256`, `license?`, `author?`, `source_url?`, `tags?` | active | Sets the license, author, source link or tags of a clip, on every pad that uses it. Empty text clears a field; `tags` replaces the old list (up to 16 tags). `source_url` must start with `http://` or `https://`. Held back like `soundboard_set_level` while a recording is active or the virtual source is on, unless "Allow the assistant to trigger soundboard clips" is turned on. Counts as one write and is recorded as one undo step labeled "Assistant" |
| `soundboard_export_bank` | `bank_id`, `folder` | active | Exports a bank as a folder: `bank.toml` and a `clips/` folder with the sound files (linked clips are copied in). Only supported sound files are copied, and only visible files inside `$HOME`. The folder must be new or empty, inside `$HOME`, and not hidden; nothing is overwritten. Pads whose file is missing or not allowed are left out and listed. Counts as one write |
| `soundboard_import_bank` | `folder` | active | Imports a bank folder made by `soundboard_export_bank` (or the app) as a new bank (at most 8 banks). Each sound is checked against its checksum when the bank file lists one, and decoded again; the report lists pads that were left out. Every pad comes in with `send_to_virtual_source` off and `gain_db` limited to ±6 dB, whatever the bank file says. The bank's `clips/` folder must be a real folder, not a link. `folder` must be a non-hidden folder inside `$HOME`. Held back like `soundboard_set_level` while a recording is active or the virtual source is on, unless "Allow the assistant to trigger soundboard clips" is turned on. Counts as one write and is recorded as one undo step labeled "Assistant" |
| `soundboard_credits` | `bank_id?` | active | Builds the credit text for the sounds on a bank (or all banks): one line per sound whose license asks for credit (CC BY and similar) with author and link, ready for a video description. Also counts sounds that need no credit and sounds with no license info (read-only) |

### Remove from mix: how a soundboard hit is taken out

While a take is recorded, the soundboard is added to the mix bus before the mix fader and the mix
limiter, and the same sound is written alone to `Soundboard.wav`. The voices in `Mix.wav` are the
live, processed signal with the faders, pan, mute and the Merged/Split rules as they were at that
moment; the voice tracks on disk are raw, so the mix cannot be built again from them without
sounding different. Instead, Norse Voice takes the hit's own samples back out: in the hit's span
(from where it started to where it stopped, plus up to 0.1 s of tail, never into the next hit) it
subtracts `Soundboard.wav` at the level the hit was mixed at. That level is read from the audio
itself and is 0 dB unless the mix fader was moved. Everything outside the span is copied
unchanged.

* With the mix fader at 0 dB and the limiter not acting, the result is exact.
* Where the mix was near full scale, the limiter may have turned it down, and a faint trace of the
  hit can remain. The answer says so.
* `Soundboard.wav` holds all pads together, so a pad that played at the same moment as a removed
  one is taken out in that span too. The answer names it.
* An Enhance version of the mix was made from the mix with the hits, so it is not used while hits
  are removed; run Enhance again to get one without them.
* The versions live in the take's `soundboard-mix/` folder; the Original export is always the
  recording as it was.

### Safety rules for studio tools (D17.10, D17.17, D17.29, D17.33)

* **In-app confirmation for recording:** The assistant can never start or resume a recording on its
  own. `record_request_start`, `record_request_resume` and `request_retake_chapter` create a pending request (`pending`) at
  the top of the app that expires after 60 seconds and requires the person to
  click to confirm. Pause (`record_pause`) and stop (`record_stop`) work without confirmation because
  both halt recording and keep everything safely on disk.
* **Small steps and mixer lock during recording:** `mixer_set` and `mixer_set_many` follow the same
  limits as `set_setting`, computed directly from `nv-dsp` metadata (at most 6 dB for `dB`/`dBFS` or
  10% of the range for other continuous units, never less than one step; switches and stepped
  choices like `high-pass.slope` snap to valid steps), and every change counts toward the limit of
  at most 5 writes per second. By default (`allow_agent_during_recording = false`), all mixer
  changes (`mixer_set`, `mixer_set_many`, `mixer_block`, `mixer_preset`, `mixer_levels`,
  `mixer_ab`, `mixer_copy_ab`, `mixer_undo`) are blocked while a take is recording **or paused** (because the
  change ends up in the mix file) until recording is stopped — unless the person has turned on
  "Allow assistant mixer adjustments during recording" in Recording Studio. On PodMic USB, the
  software blocks on the channel strip are locked (`software_processing_allowed: false`, D17.6), so
  only the mix limiter can be adjusted. Custom voice presets can be saved under new names
  (`save_voice_preset`, from a channel strip or explicit values), while overwriting, renaming, and
  deleting are only done in the app. Compare and Listen are for the person in the app only and are
  never exposed to assistants.
* **Non-destructive and undoable editing:** Raw files are never modified. All MCP edits are stored
  as entries in the edit list (`edits.toml`), labeled "Assistant" in the history. Each call becomes
  one undo step, and `edit_batch` groups up to 200 operations into one step (which can be undone
  together, or rolled back from the app with "Revert the assistant's changes"). Non-destructive
  edits (`cut`, `cut_before_playhead`, `cut_after_playhead`, `restore_cut`, `split_part`, `rename_part`, `add_chapter`, `rename_chapter`,
  `move_chapter`, `remove_chapter`, `silence_range`, `shift_track`, `choose_line_take`, `cut_unused_takes`,
  `choose_chapter_reading`, `add_marker`, `edit_batch`, `undo_assistant_edit`) are blocked during active
  recording, and while paused are restricted to already-recorded frames. Clean-up mutations and
  `remove_marker` remain blocked until stopped, and takes cannot be deleted over MCP.
  `find_clicks` (and `analyse_start` with `clicks`) **only** returns detections/markers and never
  modifies audio automatically. The assistant cannot load a new script while recording or paused and
  cannot change mode or line during active recording, though it can adjust speed (`wpm`) and go back
  one line (`prompter_prev_line`, only when the person asks) during recording, and mode/line/speed
  (`prompter_set`) while paused.
* **Restricted export folders without overwriting:** `export_take` is blocked while the take is
  recording or paused, and can write only to `Export/` in the recordings folder or to folders the
  person has already exported to from the app, so an assistant can never write to arbitrary
  directories. Existing files are never overwritten; name collisions are automatically renamed (for
  example ` (2)`).
* **Soundboard playback, path validation, and always-allowed stop (D17.33):** `soundboard_stop`
  and `soundboard_stop_all` are **always allowed** without confirmation and without rate limits,
  even while recording is active or the "Norse Voice Mix" virtual source is active. By contrast,
  `soundboard_play` (max **2 starts/s**), `soundboard_set_level`, `soundboard_undo`, `soundboard_import_folder`, `soundboard_import_bank`, `soundboard_put_library_clip`, `soundboard_generate_sound` and `soundboard_set_clip_info` are blocked
  by default (`allow_agent_soundboard = false`) during active recording/pause and while "Norse Voice
  Mix" is active, until the person turns on "Allow the assistant to trigger soundboard clips" in
  Norse Voice. MCP can never toggle that switch, delete or rename banks, preview a generated sound in
  the person's headphones, or enable routing to the virtual source: `soundboard_set_level` with `send_to_virtual_source: true` and `soundboard_configure_pad` with `send_to_virtual_source: true` are refused. It also cannot switch the soundboard back on after a fault; it tells the person to press Try again in the Soundboard tab or run `norse-voice-ctl soundboard retry`. `soundboard_configure_pad` accepts only audio files inside `$HOME` (no `..`, no
  hidden `.*` components before or after symlink resolution, no symlinks escaping `$HOME`, regular
  files in a supported audio format only, max **50 MB** and max **15 minutes**), limits `gain_db`
  to ±6 dB per call, and records changes as one undo step labeled "Assistant".

## Limits and why

The limits live in `crates/nv-mcp/src/limits.rs` as pure functions with unit tests.

* **Small steps.** A number moves by at most **6 dB** per call (`dB` and `dBFS`). For other
  continuous units (percent, Hz, ms, ratio, Q), the limit is **10% of the range** (never less than
  one step of the control). This applies to device settings (`set_setting`), the mixer (`mixer_set`,
  where `max_step_per_call` is computed from `nv-dsp` metadata), and soundboard gain
  (`soundboard_configure_pad` and `soundboard_set_level`). An assistant that wants to go from 40 to
  55 dB must make three calls. A sudden jump in gain can produce uncomfortably loud audio in
  headphones or clipping in an ongoing recording; small steps let the person hear each change and
  stop it. If the current value is unknown, the change is refused because the step cannot be
  checked.
* **At most 2 soundboard starts per second** (sliding 1 s window) for `soundboard_play`.
  `soundboard_stop` and `soundboard_stop_all` are always exempt from all rate limits and locks.
* **At most 5 writes per second** per process (sliding window). Applies to all mutating and job
  tools:
  * **Devices and presets:** `set_setting`, `mute`, `apply_profile`, `save_profile`,
    `set_transmitter_notifications`, `set_voice_mix`
  * **Recording and markers:** `record_request_start`, `record_pause`, `record_request_resume`,
    `record_stop`, `record_marker`, `add_marker`, `remove_marker`
  * **Mixer:** `mixer_set`, `mixer_set_many`, `mixer_block`, `mixer_preset`,
    `save_voice_preset`, `mixer_levels`, `mixer_ab`, `mixer_copy_ab`, `mixer_undo`
  * **Editing and cleanup:** `cut`, `cut_before_playhead`, `cut_after_playhead`, `split_at`, `delete_piece`, `clear_take`, `restore_cut`, `cut_words`, `split_part`, `rename_part`,
    `add_chapter`, `rename_chapter`, `move_chapter`, `remove_chapter`,
    `tighten_pauses` (without `preview: true`), `reduce_breaths` (without `preview: true`),
    `fix_pops` (without `preview: true`), `clean_line_gaps` (without `preview: true`),
    `fill_room_tone`, `analyse_start`, `analyse_cancel`,
    `silence_range`, `shift_track`, `choose_line_take`, `cut_unused_takes`, `choose_chapter_reading`,
    `edit_batch`, `undo_assistant_edit`
  * **Teleprompter and export:** `load_script`, `prompter_set`, `prompter_prev_line`, `request_retake_chapter`,
    `export_take`, `export_cancel`
  * **Soundboard:** `soundboard_create_bank`, `soundboard_configure_pad`, `soundboard_set_level`,
    `soundboard_undo`, `soundboard_import_folder`, `soundboard_put_library_clip`,
    `soundboard_generate_sound`, `soundboard_set_clip_info`, `soundboard_export_bank`,
    `soundboard_import_bank`, `remove_soundboard_hit`, `restore_soundboard_hit`
  * **Processing:** `enhance_take`, `transcribe_take`, `cancel_processing`, `download_model`,
    `cancel_model_download`, `choose_version`

  Reads and analysis are free (`list_devices`, `get_device_state`, `get_kept_settings`, `list_profiles`,
  `list_audio_sources`, `get_audio_status`, `get_voice_mix`, `read_meters`, `get_transmitter_notifications`,
  `studio_status`, `mixer_get`, `mixer_meters`, `list_voice_presets`, `match_voice`, `list_takes`,
  `get_take`, `get_waveform`, `edit_history`, `list_chapters`, `find_silences`, `find_breaths`, `find_pops`,
  `find_clicks`, `find_fillers`, `get_transcript`, `measure_loudness`, `check_target`, `get_script`, `prompter_status`,
  `list_line_takes`, `list_export_presets`, `export_status`, `analyse_status`, `list_soundboard_hits`, `soundboard_list`,
  `soundboard_status`, `soundboard_library_list`, `soundboard_list_sound_recipes`, `soundboard_credits`, as well as `tighten_pauses`, `reduce_breaths`, `fix_pops`, and `clean_line_gaps` when
  `preview: true` is used). A refused write tells the assistant how long to wait. This prevents an
  assistant in a loop from spamming the device or service.
* **Restricted file paths for audio and scripts (`$HOME`, non-hidden files):** `load_script` (with
  `path`) and `soundboard_configure_pad` (with `audio_path`) accept only regular, non-hidden files
  inside `$HOME` after symlink resolution (`..` and `.` components are rejected), and soundboard
  audio clips must be at most **50 MB** and **15 minutes**.
* **Real devices are written gently.** Norse Voice writes to a real device at most five times a
  second, all clients together (app, tray, command line and assistant). Quick changes to one
  setting are collected: the last value is written about 0.2 s after the last one. A long profile
  does not block other requests: status and reads are answered while it is being written.
  Simulated devices are not limited.
* **No device writes during a recording.** While a recording is running (counting in, recording or
  paused), `set_setting`, `mute` and `apply_profile` are refused with a message. Wait until the
  recording has stopped, or ask the person to do it in Norse Voice.
* **Writable parameters only.** Anything the service reports as `writable: false` (unverified on
  real hardware, or a capability the device does not have, D4, or software blocks on PodMic USB,
  D17.6) is already refused in the MCP server. The service checks it a second time.
* **No overwriting of profiles and voice presets.** `save_profile` and `save_voice_preset` create
  only new names. Names are compared case-insensitively with leading/trailing whitespace trimmed. An
  existing name is refused (for device profiles: "Overwriting a profile needs the person to confirm
  it in Norse Voice", and for voice presets: "Overwriting a voice preset needs the person to confirm
  it in Norse Voice"). The person overwrites a profile or preset in the app themselves. The MCP
  server sends `create_only: true`, so the service checks the name and writes the file under a
  single lock: a profile or preset created by someone else between the check and the save will not
  be overwritten either.
* **No deleting and no default profile.** MCP has no tools to delete profiles or voice presets,
  rename voice presets, or choose a default profile; the person does that in the app. Profiles can also
  be deleted with `norse-voice-ctl delete`; voice presets only in the app.
* **Choice names.** `"Split"` or `"split"` is mapped to the right index so the assistant does not
  have to guess numbers.
* **Profiles and voice presets can be applied.** `apply_profile` and `mixer_preset` do not follow
  the step limit: a profile is created by the person (or saved from values already reached in small
  steps), built-in voice presets have fixed, safe values, and the service checks every value. A saved (custom)
  voice preset is the exception: `mixer_preset` holds it to the step limit, so it cannot be used to
  jump further than `mixer_set` could. Each call counts as one write.

## Processing: Enhance, transcription and models (E1, T4, D17.28, D17.32)

Enhance (DeepFilterNet3) and transcription (Whisper) run on this computer in a separate worker
process, `norse-voice-enhance`, which the service starts only when there is work and which exits
60 s after its last job. Enhance always runs on the CPU (it is already 55–250× faster than real
time there, and its runtime has no GPU path). Transcription runs on the GPU through Vulkan when
the worker was built with it and a GPU is there, otherwise on the CPU.

| Tool | Arguments | Status | What it does |
|---|---|---|---|
| `enhance_take` | `take`, `track?`, `strength?` (0–1), `preview_from_s?`, `preview_seconds?` (at most 30), `model?` | active | Starts an Enhance job without a confirmation. The result is a new version of each track, `<take>/enhanced/<track>.enhanced.wav`, listed in `<take>/versions.toml`; the original is never changed and stays the selected version, so edits and exports keep working. Without `track`, every voice track (not the soundboard track). With `preview_seconds`, only that range, as a preview file |
| `choose_version` | `take`, `track?`, `version` (`original` \| `enhanced`), `strength?` (0–1) | active | Selects the active version (`original` or `enhanced`) and optional blend `strength` (`0..=1`) in `<take>/versions.toml` for one track or every voice track. Playback and export use the chosen version and strength; original audio is never modified. Refused if that version is missing or while the take is recording or paused (counts as one write) |
| `transcribe_take` | `take`, `track?`, `language?` (`auto` \| `nb` \| `en`), `model?` | active | Starts a transcription without a confirmation; the result is `transcript.json` next to the take. Without `model`, the best downloaded speech model for the language |
| `processing_status` | `job?` | active | Reads jobs (state, progress, seconds left, `backend` and `device` such as "GPU (Vulkan, …)" or "CPU (6 threads)", files made, errors, "Waiting for the recording to finish"), the worker, the GPU section, live "Listen enhanced" playback state (`listen_enhanced`, `listen_enhanced_take`, `listen_enhanced_strength`, `listen_enhanced_warning`), and model downloads (read-only) |
| `cancel_processing` | `job` | active | Cancels a queued or running job the assistant started; nothing of it is kept |
| `list_models` | `–` | active | Lists the fixed list of models with size, licence, host, whether each is downloaded and checked, and running downloads (read-only; nothing is fetched) |
| `download_model` | `id` | active | Downloads a model from the fixed list by its id. There is no address argument: the address and SHA-256 are pinned in the program. The download shows in the app with progress and Cancel |
| `cancel_model_download` | `id` | active | Cancels a download the assistant started; the part file is kept so a later download resumes |
| `get_transcript` | `take` | active | Reads a take's `transcript.json`: language, model, text, and the words with ids, times, frames, and cut state (read-only) |
| `find_fillers` | `take` | active | Scans `transcript.json` for hesitation/filler words and voiced filler gaps, returning word ids, text, start/end frames and seconds, and cut state (read-only) |
| `cut_words` | `take`, `word_ids`, `expect_version?` | active | Non-destructively cuts words by id from `transcript.json` using snapped word boundaries (at most 50 contiguous ranges per call) as **one** undo step labeled "Assistant"; blocked while recording or paused (counts as one write) |

Rules for the processing tools (D17.32 point 9):

* **No confirmation, but only on what exists:** jobs run only on existing, finished takes (not
  the take being recorded) and only with models that are already downloaded and checked. A
  missing take or model is refused with what to do next (`list_takes`, `download_model`).
* **One job at a time for the assistant:** a second job is refused while the first is queued or
  running. Jobs from the app are not limited this way, but run one after another.
* **CPU jobs wait while recording:** while a recording counts in, runs or is paused, a CPU job
  waits ("Waiting for the recording to finish"); a running Enhance job pauses and continues
  afterwards, a transcription starts over.
* **Downloads only by id:** the assistant can name a model only by its id on the fixed list. The
  worker checks the host against the list and the file against the pinned SHA-256. Nothing else
  leaves the machine.
* **Cancel only your own:** the assistant can cancel only jobs and downloads it started.
* **Deleting models is the person's:** `model-delete` is refused for MCP clients; models are
  deleted in the app (Settings › Models).
* **Sandbox:** the worker reads only the system folders, the recordings and the models, writes
  only its scratch folder (`<recordings>/.nv-processing/`) or, for a download, the models
  folder, and opens network connections only for a download (port 443), with Landlock on
  kernels that have it. A transcription that may use the GPU can also open the GPU's device
  nodes (`/dev/dri/*`, `/dev/nvidia*`) for reading, writing and device ioctls; it still cannot
  create files there, write the take or open TCP. Vulkan driver files and libraries are read
  from the system folders that are already readable.
* **GPU settings are the person's:** "Use GPU" (Auto or Off) and "Try GPU again" are in
  Settings › Processing. The service refuses `processing-set-gpu` from MCP clients, and there
  is no MCP tool for it.

### GPU (T4)

* **The worker looks, not the service.** When it starts it runs itself once more with `--probe`
  in a child process (a broken driver can only crash that child) and reports the devices, their
  names and memory in `ready`. `processing_status` shows them under `gpu`: `use_gpu`,
  `available`, `probed`, `devices`, `device` (the label jobs show), `reason` (why the GPU is not
  used) and `tripped`. The label comes from the worker and is never fixed in the program.
* **Backend choice:** `--backend auto|cpu|vulkan` on the worker. The service passes `cpu` when
  "Use GPU" is Off or the GPU was switched off, and then the worker loads no Vulkan driver at
  all. "Use GPU" is kept in `processing.toml` next to `config.toml`.
* **GPU jobs may run while recording.** A transcription the GPU can take (a GPU was found, Use
  GPU is Auto, the GPU is not switched off and the model fits the memory budget) runs during a
  recording; Enhance and transcriptions on the CPU wait. If the GPU cannot take it after all,
  the job waits for the recording to end and then runs on the CPU. Still one job at a time.
* **Memory budget:** a model is put on the GPU only if it fits in the free GPU memory minus
  1 GB and minus 40 % (so other programs, such as a game, keep room). When no model was named,
  the best installed model that fits is used, so a busy GPU gets a smaller model. A model that
  does not fit is never loaded there: the job runs on the CPU and says why, or, during a
  recording, waits with the reason.
* **Fallback and breaker:** if the GPU fails to load or run a model, the job finishes on the
  CPU and its note says so. A worker that dies or hangs during a GPU job also counts. After
  3 GPU failures in 10 minutes RustGuard switches `gpu.compute` off: jobs run on the CPU until
  the person presses "Try GPU again". A model that does not fit is not a failure.
* **Nothing leaves the machine.** The GPU path changes nothing about the network rules.

**Build.** whisper.cpp is built with fixed CPU flags (`GGML_NATIVE=OFF`, `GGML_AVX`, `GGML_AVX2`,
`GGML_FMA`, `GGML_F16C` and `GGML_BMI2` on, AVX-512 off), set in `.cargo/config.toml`, so a
build runs on any x86-64-v3 machine and does not depend on the build machine. The Vulkan
backend is the worker's cargo feature `vulkan` (`cargo build -p nv-worker --features vulkan`,
which needs the Vulkan headers and `glslc` to build, and the Vulkan loader `libvulkan.so.1` to
run; a GPU is never needed). A build without the feature reports `cpu` and the reason.

**CUDA** is not built. Because whisper.cpp is linked statically, it cannot load a CUDA backend
at run time. The plan: a separate worker built with the `whisper-rs` feature `cuda` (on a
machine with the CUDA toolkit), installed side by side and chosen with `NV_ENHANCE_BIN`. The
protocol, the probe and the status already carry any backend name, so the service needs no
change. The normal package never links CUDA.

## Adding it to Claude Code

Once `norse-voice-mcp` is in your `PATH` (packages install it in `/usr/bin`):

```sh
claude mcp add norse-voice -- norse-voice-mcp
```

The service must be running (`systemctl --user enable --now norse-voiced`). With a custom socket:

```sh
claude mcp add norse-voice -- norse-voice-mcp --socket "$XDG_RUNTIME_DIR/norse-voice/daemon.sock"
```

To try it without a microphone: start the service with simulated devices, `norse-voiced --sim
podmic-usb,wireless-micro` (add `nt-usb-plus` for a simulated NT-USB+).

A real PodMic USB (firmware 1.1.9) or NT-USB+ (firmware 1.0.9) can be controlled, but only as far
as each setting has been verified by reading and writing it from Linux (`verification` in
`get_device_state`):

* **PodMic USB:** everything RØDE Central sets can be changed: gain (`input.gain`, 22 to 63 dB),
  the high-pass filter, `processing.mode` (Off, Basic, Advanced), the Basic tone controls, the
  compressor, noise gate, Aural Exciter and Big Bottom. Mute is `read-verified`: shown and never
  changed (use the wheel). The microphone keeps its settings when unplugged, except gain, which the
  service puts back on connect.
* **NT-USB+:** gain (`input.gain`, 0 to 24 dB), the high-pass filter (Off, 75 Hz, 100 Hz) and the
  compressor, noise gate, Aural Exciter and Big Bottom switches can be changed.
* **Gain** on both is the microphone's capture volume on its sound card, the same control the
  system's volume slider moves, set in whole dB (a value in between is rounded) and at most 6 dB per
  call. `get_device_state` reads it from the sound card, so a change in the system's sound settings
  shows there. It forgets changes when it is unplugged, so
  Norse Voice keeps them and puts them back when it connects (`get_kept_settings`). If the
  microphone was changed in RØDE Central or on another computer, Norse Voice changes nothing and
  the person chooses in the app; the assistant cannot choose for them.
* On any other firmware the microphone is listed with `"controllable": false` and the reason, and
  nothing is sent to it.

## Other MCP clients

Any client that can launch a stdio server works. The standard JSON configuration (Claude Desktop,
Cursor, Zed, and others use the same pattern, though the file location varies):

```json
{
  "mcpServers": {
    "norse-voice": {
      "command": "norse-voice-mcp",
      "args": []
    }
  }
}
```

The server needs `XDG_RUNTIME_DIR` from the desktop session to find the socket. If the client
starts it without that variable, pass `--socket <path>` in `args`.

## Examples of what you can ask

* "Which microphones are connected, and what is their gain set to?"
* "Set the noise reduction for TX 1 on the Wireless Micro to High." (only verified settings can be changed on a real device)
* "Turn up the gain on the simulated PodMic by 10 dB." (the assistant makes two steps of 6 and 4 dB)
* "Turn on the noise gate and set the threshold to -45 dB."
* "Mute the microphone." / "Unmute the microphone."
* "Set the Wireless Micro to split channels." (`routing` = `"Split"`)
* "Save the settings as a new profile called Evening chat."
* "Apply the Podcast profile on the PodMic."
* "Apply the Podcast host voice preset to the Wireless Micro in the studio, and boost presence by 1.5 dB."
* "Add a mistake marker now and pause the recording."
* "Tighten pauses longer than 0.8 seconds to 0.4 seconds in the latest take, and find the breaths."
* "Mark mouth clicks in the take and check whether the loudness fits YouTube voice."
* "Export all parts from the latest take with the YouTube voice preset to the Export/ folder."

## Troubleshooting

* Logs and error messages from the server go to stderr; stdout is only for the protocol.
* "did not answer at ...": the service is not running, or the socket path is different. Start
  `norse-voiced`, or pass `--socket`.
* "not writable": the setting has not been verified against our own captures yet (CONTRIBUTING.md,
  section 3), or the device does not have that capability. That is intentional.
