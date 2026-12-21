//! Processing MCP tools: Enhance, transcription and models (phase E1, D17.32 point 9).
//!
//! The assistant may start Enhance and transcription **without a confirmation**, but only on
//! existing takes with models that are already downloaded, and only one job at a time (the
//! service enforces all three and attributes every request to the assistant). It may start a
//! model **download**, but only by the model's id on the fixed list with pinned SHA-256; there is
//! no address anywhere in these tools. The download shows in the app with progress and a Cancel
//! button, "The assistant is downloading …". Deleting models is the person's, in the app.
//!
//! GPU (phase T4): `processing_status` shows where each job runs (`backend` and a `device` label
//! such as "GPU (Vulkan, …)" that comes from the worker) and a `gpu` section (Use GPU, the
//! devices the worker found, why the GPU is not used). There is **no** tool to change "Use GPU"
//! or "Try GPU again": those are the person's, in Settings › Processing, and the service refuses
//! `processing-set-gpu` from MCP clients.

use crate::NorseVoiceMcp;
use crate::studio::opt_str_arg;
use crate::tools::{Args, Conn, missing, ok_json, read_only, str_arg, tool, unexpected, write};
use nv_ipc::{
    ModelIdRequest, PreviewRange, ProcessingCancelRequest, ProcessingJobSpec,
    ProcessingStartRequest, ProcessingStatusRequest, Request, Response, StudioCaller, StudioEditOp,
    StudioTakeDetail, StudioTransportState, TranscriptDoc, cut_words_ops, is_filler_word,
    merged_cuts, word_cut_state, word_cuts,
};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Value as J, json};

/// The most words `get_transcript` returns with times.
const MAX_WORDS: usize = 5000;

/// Processing MCP tools (E1).
pub(crate) fn tool_list() -> Vec<Tool> {
    vec![
        tool(
            "enhance_take",
            "Enhance a recorded take with DeepFilterNet3 (noise and room removal) on this \
             computer. The result is a NEW version of each track (take/enhanced/<track>.enhanced.\
             wav); the original is never changed and stays selected until the Enhanced \
             version is chosen (in the app, or with choose_version), so edits and exports keep working. Only existing, \
             finished takes and a downloaded model (list_models / download_model); the \
             assistant may run one processing job at a time. Without a track, every voice track \
             is enhanced (not the soundboard track). With preview_seconds, only that range is \
             enhanced into a short preview file. Returns the job; follow it with \
             processing_status.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id from list_takes." },
                    "track": {
                        "type": "string",
                        "description": "Track file or name (for example Mix.wav). Default: every voice track."
                    },
                    "strength": {
                        "type": "number", "minimum": 0, "maximum": 1,
                        "description": "Strength 0..1 stored with the version (a blend at playback and export). Default 1."
                    },
                    "preview_from_s": {
                        "type": "number", "minimum": 0,
                        "description": "Preview: start in seconds (with preview_seconds)."
                    },
                    "preview_seconds": {
                        "type": "number", "exclusiveMinimum": 0, "maximum": 30,
                        "description": "Preview: length in seconds (at most 30). Makes a preview file, not a version."
                    },
                    "model": {
                        "type": "string",
                        "description": "Model id from list_models. Default deepfilternet3."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "transcribe_take",
            "Transcribe one track of a recorded take with Whisper on this computer into \
             transcript.json next to the take (words with times, for text-based editing). Only \
             existing, finished takes and a downloaded speech model (list_models / \
             download_model); the assistant may run one processing job at a time. Returns the \
             job; follow it with processing_status, then read it with get_transcript.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id from list_takes." },
                    "track": {
                        "type": "string",
                        "description": "Track file or name. Default: the first voice track."
                    },
                    "language": {
                        "type": "string", "enum": ["auto", "nb", "en"],
                        "description": "Spoken language. Default auto."
                    },
                    "model": {
                        "type": "string",
                        "description": "Speech model id from list_models. Default: the best downloaded one for the language."
                    }
                },
                "required": ["take"]
            }),
            write(),
        ),
        tool(
            "processing_status",
            "Read Enhance and transcription jobs (running and queued first, then the last \
             finished ones) with progress, seconds left, where they run (backend cpu or vulkan, \
             and a device label such as \"GPU (Vulkan, …)\" or \"CPU (6 threads)\"), the files \
             they made and why one failed or waits (\"Waiting for the recording to finish\": CPU \
             jobs wait while a recording runs; transcriptions on the GPU may run during it), plus \
             the worker, the GPU (gpu: use_gpu, devices, available, reason, tripped), live \
             playback listening state (listen_enhanced), and model downloads. Read-only; Use GPU, \
             Try GPU again, and Listen enhanced are the person's, in the app.",
            json!({
                "type": "object",
                "properties": {
                    "job": { "type": "string", "description": "Only this job id (job-1, ...)." }
                }
            }),
            read_only(),
        ),
        tool(
            "cancel_processing",
            "Cancel a queued or running Enhance or transcription job that the assistant \
             started. Nothing of a cancelled job is kept; the original take is untouched.",
            json!({
                "type": "object",
                "properties": {
                    "job": { "type": "string", "description": "Job id from enhance_take, transcribe_take or processing_status." }
                },
                "required": ["job"]
            }),
            write(),
        ),
        tool(
            "list_models",
            "List the models on Norse Voice's fixed list (Enhance and speech) with size, licence, \
             the host they come from, whether each is downloaded and checked, and running \
             downloads. Read-only; nothing is fetched.",
            json!({ "type": "object", "properties": {} }),
            read_only(),
        ),
        tool(
            "download_model",
            "Download a model from Norse Voice's fixed list, by its id from list_models (no \
             address can be given: the address and SHA-256 are fixed in the program). The \
             download shows in the app with progress and Cancel (\"The assistant is \
             downloading …\") and is checked against the pinned SHA-256. Returns at once; \
             follow it with list_models or processing_status.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Model id from list_models, for example nb-whisper-small." }
                },
                "required": ["id"]
            }),
            write(),
        ),
        tool(
            "cancel_model_download",
            "Cancel a model download the assistant started. The part file is kept so a later \
             download resumes.",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Model id of the download." }
                },
                "required": ["id"]
            }),
            write(),
        ),
        tool(
            "get_transcript",
            "Read a take's transcript.json (made by transcribe_take): language, model, the text, \
             and the words with start and end in seconds, frames, cut state, and their ids. \
             Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id from list_takes." }
                },
                "required": ["take"]
            }),
            read_only(),
        ),
        tool(
            "find_fillers",
            "Scan a take's transcript.json for hesitation/filler words (such as \"eh\", \"ehm\", \
             \"øh\", \"um\", \"uh\", \"er\" in English) and voiced filler gaps, returning word \
             ids, text, start and end frames and seconds, and cut state. Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id from list_takes." }
                },
                "required": ["take"]
            }),
            read_only(),
        ),
        tool(
            "cut_words",
            "Non-destructively cut one or more words from a stopped take's transcript.json as \
             ONE undoable assistant step labeled \"Assistant\". Neighbouring word ids are merged \
             into one snapped cut using the word boundaries in transcript.json. At most 50 \
             contiguous word ranges per call; raw audio files are never modified.",
            json!({
                "type": "object",
                "properties": {
                    "take": { "type": "string", "description": "Take id of a stopped take." },
                    "word_ids": {
                        "type": "array",
                        "items": { "type": "integer", "minimum": 0 },
                        "minItems": 1,
                        "description": "Word ids from get_transcript or find_fillers to cut (at most 50 contiguous ranges per call)."
                    },
                    "expect_version": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional edit-list version from get_take or edit_history to reject concurrent edits."
                    }
                },
                "required": ["take", "word_ids"]
            }),
            write(),
        ),
        choose_version_tool(true),
    ]
}

/// `choose_version`, with the version made by `voice_fx_apply` only while voice effects are
/// switched on (D17.58).
pub(crate) fn choose_version_tool(voice_fx: bool) -> Tool {
    let (about, versions) = if voice_fx {
        (
            "Choose the active version (\"original\", \"enhanced\", or \"voice-fx\" for the \
             one voice_fx_apply made) and optional blend strength \
             (0..=1) for a recorded take or one of its voice tracks in versions.toml. Original \
             audio is never changed; playback and export use the selected version and strength. \
             Refused if the version does not exist yet (run enhance_take or voice_fx_apply first) or while the \
             take is recording or paused. Counts as one write.",
            json!(["original", "enhanced", "voice-fx"]),
        )
    } else {
        (
            "Choose the active version (\"original\" or \"enhanced\") and optional blend strength \
             (0..=1) for a recorded take or one of its voice tracks in versions.toml. Original \
             audio is never changed; playback and export use the selected version and strength. \
             Refused if the version does not exist yet (run enhance_take first) or while the \
             take is recording or paused. Counts as one write.",
            json!(["original", "enhanced"]),
        )
    };
    tool(
        "choose_version",
        about,
        json!({
            "type": "object",
            "properties": {
                "take": { "type": "string", "description": "Take id from list_takes." },
                "track": {
                    "type": "string",
                    "description": "Track file or name (for example Mix.wav). Default: every voice track with that version."
                },
                "version": {
                    "type": "string",
                    "enum": versions,
                    "description": "Active version for playback and export."
                },
                "strength": {
                    "type": "number",
                    "minimum": 0,
                    "maximum": 1,
                    "description": "Blend strength 0..1 between original (0) and enhanced (1)."
                }
            },
            "required": ["take", "version"]
        }),
        write(),
    )
}

/// Runs a processing tool, or `None` when `name` is not one.
pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    args: &Args,
) -> Option<Result<CallToolResult, String>> {
    match name {
        "enhance_take" => Some(enhance_take(server, args)),
        "transcribe_take" => Some(transcribe_take(server, args)),
        "processing_status" => Some(processing_status(server, args)),
        "cancel_processing" => Some(cancel_processing(server, args)),
        "list_models" => Some(list_models(server)),
        "download_model" => Some(download_model(server, args)),
        "cancel_model_download" => Some(cancel_model_download(server, args)),
        "get_transcript" => Some(get_transcript(server, args)),
        "find_fillers" => Some(find_fillers(server, args)),
        "cut_words" => Some(cut_words(server, args)),
        "choose_version" => Some(choose_version(server, args)),
        _ => None,
    }
}

fn opt_f64_arg(args: &Args, name: &str) -> Result<Option<f64>, String> {
    match args.get(name) {
        None | Some(J::Null) => Ok(None),
        Some(J::Number(n)) => n
            .as_f64()
            .filter(|v| v.is_finite())
            .map(Some)
            .ok_or_else(|| format!("The argument {name:?} must be a number.")),
        Some(_) => Err(format!("The argument {name:?} must be a number.")),
    }
}

fn job_json(r: Response) -> Result<CallToolResult, String> {
    match r {
        Response::ProcessingJob(j) => Ok(ok_json(&json!({ "job": j.job }))),
        other => Err(unexpected(&other)),
    }
}

fn take_summary(conn: &mut Conn, take: &str) -> Result<nv_ipc::StudioTakeSummary, String> {
    match conn.call(&Request::StudioGetTake { take: take.into() })? {
        Response::StudioTake { take } => Ok(take.summary),
        other => Err(unexpected(&other)),
    }
}

fn preview_range_frames(from: f64, secs: f64, rate: u32) -> Result<PreviewRange, String> {
    if !(secs > 0.0 && secs <= nv_ipc::MAX_PREVIEW_SECS) {
        return Err(format!(
            "preview_seconds must be above 0 and at most {}.",
            nv_ipc::MAX_PREVIEW_SECS
        ));
    }
    if from < 0.0 {
        return Err("preview_from_s must be 0 or more.".into());
    }
    let rate = f64::from(rate.max(1));
    let from_frame = (from * rate).round() as u64;
    let len_frames = (secs * rate).round() as u64;
    let to_frame = from_frame
        .checked_add(len_frames)
        .ok_or_else(|| "preview_from_s is too large.".to_owned())?;
    Ok(PreviewRange {
        from_frame,
        to_frame,
    })
}

fn enhance_take(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    server.take_write()?;
    let take = str_arg(args, "take")?.to_owned();
    let strength = opt_f64_arg(args, "strength")?;
    if let Some(s) = strength
        && !(0.0..=1.0).contains(&s)
    {
        return Err("strength must be between 0 and 1.".into());
    }
    let from = opt_f64_arg(args, "preview_from_s")?;
    let secs = opt_f64_arg(args, "preview_seconds")?;
    let mut conn = Conn::open(server)?;
    let preview = match (from, secs) {
        (None, None) => None,
        (from, Some(secs)) => {
            let rate = take_summary(&mut conn, &take)?.rate;
            Some(preview_range_frames(from.unwrap_or(0.0), secs, rate)?)
        }
        (Some(_), None) => {
            return Err("Give preview_seconds with preview_from_s.".into());
        }
    };
    let req = Request::ProcessingStart(ProcessingStartRequest {
        job: ProcessingJobSpec::Enhance {
            take,
            track: opt_str_arg(args, "track")?.map(str::to_owned),
            strength: strength.map(|s| s as f32),
            preview,
            model: opt_str_arg(args, "model")?.map(str::to_owned),
        },
        by: StudioCaller::Agent,
    });
    job_json(conn.call(&req)?)
}

fn transcribe_take(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    server.take_write()?;
    let req = Request::ProcessingStart(ProcessingStartRequest {
        job: ProcessingJobSpec::Transcribe {
            take: str_arg(args, "take")?.to_owned(),
            track: opt_str_arg(args, "track")?.map(str::to_owned),
            model: opt_str_arg(args, "model")?.map(str::to_owned),
            language: opt_str_arg(args, "language")?.map(str::to_owned),
        },
        by: StudioCaller::Agent,
    });
    job_json(Conn::open(server)?.call(&req)?)
}

fn processing_status(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let req = Request::ProcessingStatus(ProcessingStatusRequest {
        job: opt_str_arg(args, "job")?.map(str::to_owned),
    });
    match Conn::open(server)?.call(&req)? {
        Response::Processing(r) => Ok(ok_json(&json!(r.status))),
        other => Err(unexpected(&other)),
    }
}

fn cancel_processing(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    server.take_write()?;
    let req = Request::ProcessingCancel(ProcessingCancelRequest {
        job: str_arg(args, "job")?.to_owned(),
        by: StudioCaller::Agent,
    });
    job_json(Conn::open(server)?.call(&req)?)
}

fn list_models(server: &NorseVoiceMcp) -> Result<CallToolResult, String> {
    match Conn::open(server)?.call(&Request::ModelsList)? {
        Response::Models(r) => Ok(ok_json(&json!({
            "models": r.models,
            "free_bytes": r.free_bytes,
        }))),
        other => Err(unexpected(&other)),
    }
}

fn download_model(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    server.take_write()?;
    let req = Request::ModelDownloadStart(ModelIdRequest {
        id: str_arg(args, "id")?.to_owned(),
        by: StudioCaller::Agent,
    });
    match Conn::open(server)?.call(&req)? {
        Response::ModelDownload(r) => Ok(ok_json(&json!({ "download": r.download }))),
        other => Err(unexpected(&other)),
    }
}

fn cancel_model_download(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    server.take_write()?;
    let req = Request::ModelDownloadCancel(ModelIdRequest {
        id: str_arg(args, "id")?.to_owned(),
        by: StudioCaller::Agent,
    });
    match Conn::open(server)?.call(&req)? {
        Response::ModelDownload(r) => Ok(ok_json(&json!({ "download": r.download }))),
        other => Err(unexpected(&other)),
    }
}

fn load_transcript_doc(take_dir: &std::path::Path, take: &str) -> Result<TranscriptDoc, String> {
    let path = take_dir.join(nv_ipc::worker::TRANSCRIPT_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "Take \"{take}\" has no transcript yet. Start one with transcribe_take."
            ));
        }
        Err(e) => {
            return Err(format!(
                "transcript.json of take \"{take}\" cannot be read: {e}."
            ));
        }
    };
    TranscriptDoc::from_json(&text).map_err(|e| format!("transcript.json of take \"{take}\": {e}"))
}

fn take_detail(conn: &mut Conn, take: &str) -> Result<StudioTakeDetail, String> {
    match conn.call(&Request::StudioGetTake { take: take.into() })? {
        Response::StudioTake { take } => Ok(take),
        other => Err(unexpected(&other)),
    }
}

fn ensure_take_editable(conn: &mut Conn, take: &str) -> Result<(), String> {
    let status = match conn.call(&Request::StudioStatus)? {
        Response::StudioStatus { status } => status,
        other => return Err(unexpected(&other)),
    };
    if status.take_id.as_deref() == Some(take)
        && matches!(
            status.state,
            StudioTransportState::Recording
                | StudioTransportState::CountIn
                | StudioTransportState::Paused
        )
    {
        return Err("Stop the recording before editing this take.".into());
    }
    Ok(())
}

fn parse_word_ids(args: &Args) -> Result<Vec<u32>, String> {
    let arr = match args.get("word_ids") {
        Some(J::Array(arr)) => arr,
        Some(_) => return Err("The argument \"word_ids\" must be a list of word ids.".into()),
        None => return Err(missing("word_ids")),
    };
    if arr.is_empty() {
        return Err("No word_ids were given. Pass one or more word ids from get_transcript or find_fillers.".into());
    }
    let mut ids = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(v) = item.as_u64().and_then(|n| u32::try_from(n).ok()) else {
            return Err(format!(
                "Element #{} in \"word_ids\" must be a non-negative word id.",
                idx + 1
            ));
        };
        ids.push(v);
    }
    Ok(ids)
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

fn get_transcript(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let detail = take_detail(&mut Conn::open(server)?, take)?;
    let doc = load_transcript_doc(&detail.summary.path, take)?;
    let rate = doc.effective_rate(detail.summary.rate);
    let cuts = word_cuts(&doc, &detail.edits.cuts, detail.summary.rate);
    let joined: Vec<&str> = doc.words.iter().map(|w| w.text.as_str()).collect();
    let listed: Vec<J> = doc
        .words
        .iter()
        .zip(cuts.iter())
        .take(MAX_WORDS)
        .map(|(w, &cut_state)| {
            let from = doc.frame_of(w.start, rate);
            let to = doc.frame_of(w.end, rate);
            json!({
                "id": w.id,
                "text": w.text,
                "start": w.start,
                "end": w.end,
                "start_frame": from,
                "end_frame": to,
                "filler": w.filler,
                "low": w.low,
                "cut": cut_state.is_cut(),
                "cut_state": cut_state.as_str(),
            })
        })
        .collect();
    Ok(ok_json(&json!({
        "take": take,
        "track": doc.track,
        "language": doc.language,
        "model": doc.model.id,
        "rate": rate,
        "duration": doc.duration,
        "text": joined.join(" "),
        "word_count": doc.words.len(),
        "words": listed,
        "words_truncated": doc.words.len() > MAX_WORDS,
    })))
}

fn find_fillers(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let detail = take_detail(&mut Conn::open(server)?, take)?;
    let doc = load_transcript_doc(&detail.summary.path, take)?;
    let rate = doc.effective_rate(detail.summary.rate);
    let union = merged_cuts(&detail.edits.cuts);
    let cuts = word_cuts(&doc, &detail.edits.cuts, detail.summary.rate);
    let fillers: Vec<J> = doc
        .words
        .iter()
        .zip(cuts.iter())
        .filter(|(w, _)| w.filler || is_filler_word(&w.text, &doc.language))
        .map(|(w, &cut_state)| {
            let from = doc.frame_of(w.start, rate);
            let to = doc.frame_of(w.end, rate);
            json!({
                "id": w.id,
                "text": w.text,
                "start": w.start,
                "end": w.end,
                "start_frame": from,
                "end_frame": to,
                "p": w.p,
                "cut": cut_state.is_cut(),
                "cut_state": cut_state.as_str(),
            })
        })
        .collect();
    let possible_fillers: Vec<J> = doc
        .gaps
        .iter()
        .filter(|g| g.kind == "possible-filler")
        .map(|g| {
            let from = doc.frame_of(g.start, rate);
            let to = doc.frame_of(g.end, rate);
            let cut_state = word_cut_state(&union, from, to);
            json!({
                "id": g.id,
                "after_word_id": g.after,
                "start": g.start,
                "end": g.end,
                "start_frame": from,
                "end_frame": to,
                "cut": cut_state.is_cut(),
                "cut_state": cut_state.as_str(),
            })
        })
        .collect();
    Ok(ok_json(&json!({
        "take": take,
        "language": doc.language,
        "rate": rate,
        "filler_count": fillers.len(),
        "fillers": fillers,
        "possible_filler_count": possible_fillers.len(),
        "possible_fillers": possible_fillers,
    })))
}

fn cut_words(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let raw_ids = parse_word_ids(args)?;
    let expect_version = opt_u64_arg(args, "expect_version")?;

    let mut conn = Conn::open(server)?;
    ensure_take_editable(&mut conn, take)?;
    let detail = take_detail(&mut conn, take)?;
    if let Some(expected) = expect_version
        && expected != detail.edits.version
    {
        return Err(format!(
            "The edits changed since you read them (expected version {expected}, current version is \
             {}). Read them again with get_take or edit_history.",
            detail.edits.version
        ));
    }

    let doc = load_transcript_doc(&detail.summary.path, take)?;
    let rate = doc.effective_rate(detail.summary.rate);
    let (sorted_ids, cut_ops) = cut_words_ops(&doc, detail.summary.rate, &raw_ids, "transcript")?;
    let mut ops = Vec::with_capacity(cut_ops.len());
    let mut cut_summaries = Vec::with_capacity(cut_ops.len());
    for c in cut_ops {
        if let StudioEditOp::Cut { from, to, .. } = &c.op {
            cut_summaries.push(json!({
                "from_word_id": c.from_word_id,
                "to_word_id": c.to_word_id,
                "from": *from,
                "to": *to,
                "from_secs": *from as f64 / f64::from(rate),
                "to_secs": *to as f64 / f64::from(rate),
            }));
        }
        ops.push(c.op);
    }

    server.take_write()?;
    let (resp_take, applied) = match conn.call(&Request::StudioEditApply {
        take: take.to_owned(),
        ops,
        by: StudioCaller::Agent,
        label: "Assistant".into(),
        expect_version,
    })? {
        Response::StudioEditApplied { take, applied } => (take, applied),
        other => return Err(unexpected(&other)),
    };

    Ok(ok_json(&json!({
        "take": resp_take,
        "version": applied.version,
        "step": applied.step,
        "by": applied.by,
        "label": applied.label,
        "edited_frames": applied.edited_frames,
        "edited_duration_secs": applied.edited_frames as f64 / f64::from(rate),
        "ranges_cut": cut_summaries.len(),
        "word_ids": sorted_ids,
        "cuts": cut_summaries,
        "note": format!(
            "Cut {} word(s) across {} range(s) as one undoable assistant step.",
            sorted_ids.len(),
            cut_summaries.len()
        ),
    })))
}

fn choose_version(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?.to_owned();
    let track = opt_str_arg(args, "track")?.map(str::to_owned);
    let version = str_arg(args, "version")?.to_owned();
    if !matches!(version.as_str(), "original" | "enhanced" | "voice-fx") {
        let known = if server.experimental().voice_fx {
            "\"original\", \"enhanced\" or \"voice-fx\""
        } else {
            "\"original\" or \"enhanced\""
        };
        return Err(format!("Unknown version {version:?}; choose {known}."));
    }
    let strength = opt_f64_arg(args, "strength")?;
    if let Some(s) = strength
        && !(0.0..=1.0).contains(&s)
    {
        return Err("strength must be between 0 and 1.".into());
    }
    server.take_write()?;
    let req = Request::ProcessingStart(ProcessingStartRequest {
        job: ProcessingJobSpec::ChooseVersion {
            take,
            track,
            version: Some(version),
            strength: strength.map(|s| s as f32),
        },
        by: StudioCaller::Agent,
    });
    match Conn::open(server)?.call(&req)? {
        Response::ProcessingJob(j) => Ok(ok_json(&json!({
            "take": j.job.take,
            "tracks": j.job.tracks,
            "version": j.job.version,
            "strength": j.job.strength,
            "versions": j.job.versions,
        }))),
        other => Err(unexpected(&other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The status the tool returns carries where jobs run and the GPU section; no tool changes
    /// the GPU settings (no new agent powers).
    #[test]
    fn the_status_shows_the_gpu_and_no_tool_changes_it() {
        let status = nv_ipc::ProcessingStatus {
            gpu: nv_ipc::ProcessingGpuStatus {
                available: true,
                probed: true,
                device: Some("GPU (Vulkan, Test GPU)".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let v = json!(status);
        assert_eq!(v["gpu"]["use_gpu"], "auto");
        assert_eq!(v["gpu"]["device"], "GPU (Vulkan, Test GPU)");
        assert_eq!(v["gpu"]["available"], true);
        let tools = tool_list();
        let status_tool = tools
            .iter()
            .find(|t| t.name == "processing_status")
            .unwrap();
        assert!(
            status_tool
                .description
                .as_deref()
                .unwrap()
                .contains("vulkan")
        );
        for t in &tools {
            let text = format!("{} {}", t.name, t.description.as_deref().unwrap_or(""));
            assert!(!t.name.contains("gpu"), "{text}");
        }
    }

    #[test]
    fn preview_range_frames_rejects_huge_start_without_overflow() {
        assert_eq!(
            preview_range_frames(1.5, 10.0, 48_000).unwrap(),
            PreviewRange {
                from_frame: 72_000,
                to_frame: 552_000,
            }
        );
        assert!(preview_range_frames(1e20, 10.0, 48_000).is_err());
        assert!(preview_range_frames(-0.1, 10.0, 48_000).is_err());
        assert!(preview_range_frames(0.0, 0.0, 48_000).is_err());
    }
}
