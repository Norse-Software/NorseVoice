//! `voice_fx_apply`: "Apply voice effect…" on a finished take (VX7, D17.56).
//!
//! A processing job like Enhance: no confirmation, because the recording is never changed; only
//! finished takes; one job at a time for the assistant (the service enforces this). The version
//! is not chosen unless `use_version` is given, as with `enhance_take`.

use crate::NorseVoiceMcp;
use crate::script::opt_bool_arg;
use crate::tools::{Args, Conn, ok_json, str_arg, tool, unexpected, write};
use nv_ipc::{
    ProcessingJobSpec, ProcessingStartRequest, Request, Response, StudioCaller, VoiceFxApply,
};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Value as J, json};

pub(crate) fn tool_list() -> Vec<Tool> {
    vec![tool(
        "voice_fx_apply",
        "Apply a voice effect to a recorded, finished take afterwards. Always made from the raw \
         tracks, so an effect that was on while recording is not applied twice. Non-destructive: \
         it makes a NEW version of each voice track and of the mix (take/voice-fx/<track>.\
         voice-fx.wav), in sync with the recording; the recorded files are never changed. The \
         version is only listed, not used, until choose_version selects \"voice-fx\", or with \
         use_version = true. Applying again replaces the version made before. The mix is put \
         together again from all voice tracks with the mixer settings as they are now. The \
         assistant may run one processing job at a time. Returns the job; follow it with \
         processing_status and stop it with cancel_processing.",
        json!({
            "type": "object",
            "properties": {
                "take": { "type": "string", "description": "Take id from list_takes." },
                "effect": {
                    "type": "string",
                    "description": "Effect id: deeper, higher, giant, tiny, robot, walkie-talkie, phone-call, megaphone, cave, echo, disguise, or the id of a saved effect (voice_fx_list)."
                },
                "amount": {
                    "type": "number", "minimum": 0, "maximum": 100,
                    "description": "The effect's slider, 0 to 100. Default 50. A saved effect has none."
                },
                "tracks": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Voice track files or names (for example \"01 TX1.wav\"). Default: every voice track."
                },
                "voice_settings": {
                    "type": "boolean",
                    "description": "Shape the voice with the mixer's voice settings (EQ, compressor and so on) before the effect. Default true."
                },
                "use_version": {
                    "type": "boolean",
                    "description": "Play and export the new version as soon as it is made. Default false."
                }
            },
            "required": ["take", "effect"]
        }),
        write(),
    )]
}

pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    args: &Args,
) -> Option<Result<CallToolResult, String>> {
    (name == "voice_fx_apply").then(|| apply(server, args))
}

fn request(args: &Args) -> Result<VoiceFxApply, String> {
    let amount = match args.get("amount") {
        None | Some(J::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .filter(|a| (0.0..=100.0).contains(a))
                .ok_or("amount must be a number from 0 to 100.")? as f32,
        ),
    };
    let tracks = match args.get("tracks") {
        None | Some(J::Null) => Vec::new(),
        Some(J::Array(a)) => a
            .iter()
            .map(|t| match t.as_str().map(str::trim) {
                Some(t) if !t.is_empty() => Ok(t.to_owned()),
                _ => Err("Every item in \"tracks\" must be a track file or name.".to_owned()),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err("The argument \"tracks\" must be a list of strings.".into()),
    };
    Ok(VoiceFxApply {
        take: str_arg(args, "take")?.to_owned(),
        tracks,
        effect: str_arg(args, "effect")?.to_owned(),
        amount,
        voice_settings: opt_bool_arg(args, "voice_settings")?.unwrap_or(true),
        select: opt_bool_arg(args, "use_version")?.unwrap_or(false),
        preview: None,
    })
}

fn apply(server: &NorseVoiceMcp, args: &Args) -> Result<CallToolResult, String> {
    let job = request(args)?;
    server.take_write()?;
    let req = Request::ProcessingStart(ProcessingStartRequest {
        job: ProcessingJobSpec::VoiceFx(job),
        by: StudioCaller::Agent,
    });
    match Conn::open(server)?.call(&req)? {
        Response::ProcessingJob(j) => Ok(ok_json(&json!({ "job": j.job }))),
        other => Err(unexpected(&other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: J) -> Args {
        match v {
            J::Object(m) => m,
            _ => unreachable!(),
        }
    }

    #[test]
    fn the_arguments_are_checked_and_the_version_is_not_chosen_by_itself() {
        let r = request(&args(json!({ "take": "t", "effect": "robot" }))).unwrap();
        assert!(!r.select && r.voice_settings && r.tracks.is_empty() && r.amount.is_none());
        let r = request(&args(json!({
            "take": "t", "effect": "robot", "amount": 70, "tracks": ["01 TX1.wav"],
            "voice_settings": false, "use_version": true
        })))
        .unwrap();
        assert!(r.select && !r.voice_settings);
        assert_eq!(
            (r.amount, r.tracks),
            (Some(70.0), vec!["01 TX1.wav".to_owned()])
        );
        for bad in [
            json!({ "take": "t" }),
            json!({ "effect": "robot" }),
            json!({ "take": "t", "effect": "robot", "amount": 101 }),
            json!({ "take": "t", "effect": "robot", "amount": "50" }),
            json!({ "take": "t", "effect": "robot", "tracks": "01 TX1.wav" }),
            json!({ "take": "t", "effect": "robot", "tracks": [""] }),
            json!({ "take": "t", "effect": "robot", "use_version": "yes" }),
        ] {
            assert!(request(&args(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_description_names_every_ready_made_effect() {
        let list = tool_list();
        let schema = serde_json::to_string(&*list[0].input_schema).unwrap();
        for e in nv_dsp::VoiceEffect::READY {
            assert!(schema.contains(e.id()), "{}", e.id());
        }
    }
}
