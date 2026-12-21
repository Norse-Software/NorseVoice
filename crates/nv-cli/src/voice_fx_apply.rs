//! `norse-voice-ctl studio apply-effect`: "Apply voice effect…" on a finished take (VX7).

use crate::args::{GlobalFlags, parse_global_flag, take_flag_value};
use crate::studio::StudioCommand;
use nv_ipc::{
    Client, ProcessingJobSpec, ProcessingJobStatus, ProcessingStartRequest, ProcessingState,
    ProcessingStatusRequest, Request, Response, StudioCaller, VOICE_FX_VERSION, VoiceFxApply,
};
use std::io::{self, Write};
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(200);
/// A job that has not moved for this long is given up on (it waits while a recording runs).
const WAIT: Duration = Duration::from_secs(3600);

/// What `apply-effect` does.
#[derive(Clone, Debug, PartialEq)]
pub enum ApplyFx {
    /// Make the version (and choose it unless `--no-select`).
    Apply { job: VoiceFxApply, wait: bool },
    /// `on` plays the version made before, `off` goes back to the original.
    Choose { take: String, on: bool },
}

const USAGE: &str = "Usage: norse-voice-ctl studio apply-effect <take> <effect> [--amount <0-100>] \
                     [--track <name>]... [--plain] [--no-select] [--wait]";

/// Parses everything after `studio apply-effect`.
pub fn parse<I: Iterator<Item = String>>(
    mut args: I,
    globals: &mut GlobalFlags,
) -> Result<StudioCommand, String> {
    let mut pos = Vec::new();
    let mut job = VoiceFxApply {
        voice_settings: true,
        select: true,
        ..VoiceFxApply::default()
    };
    let (mut wait, mut flags) = (false, false);
    while let Some(token) = args.next() {
        if parse_global_flag(&token, &mut args, globals)? {
            continue;
        }
        flags |= token.starts_with("--");
        if let Some(v) = take_flag_value(&token, "--amount", &mut args, "a number from 0 to 100")? {
            let a = v
                .trim_end_matches('%')
                .parse::<f32>()
                .ok()
                .filter(|a| (0.0..=100.0).contains(a))
                .ok_or_else(|| format!("'--amount {v}' is not a number from 0 to 100."))?;
            job.amount = Some(a);
        } else if let Some(v) = take_flag_value(&token, "--track", &mut args, "a track name")? {
            job.tracks.push(v);
        } else {
            match token.as_str() {
                "--plain" => job.voice_settings = false,
                "--no-select" => job.select = false,
                "--wait" => wait = true,
                t if t.starts_with("--") => {
                    return Err(format!(
                        "Unknown option '{t}' for 'studio apply-effect'. {USAGE}"
                    ));
                }
                _ => pos.push(token),
            }
        }
    }
    if globals.help || globals.version {
        return Ok(StudioCommand::Help);
    }
    let [take, effect] = <[String; 2]>::try_from(pos)
        .map_err(|_| format!("'studio apply-effect' needs a take id and an effect. {USAGE}"))?;
    if matches!(effect.as_str(), "on" | "off") {
        if flags {
            return Err(format!(
                "'studio apply-effect <take> {effect}' takes no options. {USAGE}"
            ));
        }
        return Ok(StudioCommand::ApplyEffect(ApplyFx::Choose {
            take,
            on: effect == "on",
        }));
    }
    job.take = take;
    job.effect = effect;
    Ok(StudioCommand::ApplyEffect(ApplyFx::Apply { job, wait }))
}

fn job(client: &mut Client, req: &Request) -> io::Result<ProcessingJobStatus> {
    match client.call(req)? {
        Response::ProcessingJob(j) => Ok(j.job),
        Response::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::other(format!(
            "The service sent an answer this program does not expect ({other:?}). Update norse-voice-ctl and norse-voiced together."
        ))),
    }
}

fn start(client: &mut Client, spec: ProcessingJobSpec) -> io::Result<ProcessingJobStatus> {
    // From the command line it is the person's own change (night decision 37).
    let req = Request::ProcessingStart(ProcessingStartRequest {
        job: spec,
        by: StudioCaller::User,
    });
    job(client, &req)
}

/// Runs the command.
pub fn run(cmd: ApplyFx, client: &mut Client, json: bool, out: &mut impl Write) -> io::Result<()> {
    let (spec, wait, chosen) = match cmd {
        ApplyFx::Choose { take, on } => {
            let version = if on { VOICE_FX_VERSION } else { "original" };
            let j = start(
                client,
                ProcessingJobSpec::ChooseVersion {
                    take,
                    track: None,
                    version: Some(version.into()),
                    strength: None,
                },
            )?;
            if json {
                return json_line(out, &j);
            }
            return if on {
                writeln!(
                    out,
                    "Take '{}' now plays and exports with the voice effect.",
                    j.take
                )
            } else {
                writeln!(out, "Take '{}' now plays and exports the original.", j.take)
            };
        }
        ApplyFx::Apply { job, wait } => {
            let chosen = job.select;
            (ProcessingJobSpec::VoiceFx(job), wait, chosen)
        }
    };
    let mut j = start(client, spec)?;
    let deadline = Instant::now() + WAIT;
    while wait && !j.state.is_final() {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("Timed out waiting for job '{}'; it is still running.", j.id),
            ));
        }
        thread::sleep(POLL);
        j = status(client, &j.id)?;
    }
    if json {
        json_line(out, &j)?;
    }
    match j.state {
        ProcessingState::Failed => Err(io::Error::other(
            j.error.unwrap_or_else(|| format!("Job '{}' failed.", j.id)),
        )),
        ProcessingState::Cancelled => {
            Err(io::Error::other(format!("Job '{}' was cancelled.", j.id)))
        }
        _ if json => Ok(()),
        ProcessingState::Completed => {
            writeln!(
                out,
                "Voice effect applied to take '{}': {} new file{}. The recording is unchanged.",
                j.take,
                j.outputs.len(),
                if j.outputs.len() == 1 { "" } else { "s" },
            )?;
            if let Some(n) = &j.note {
                writeln!(out, "{n}")?;
            }
            let take = &j.take;
            if chosen {
                writeln!(
                    out,
                    "It is used for playback and export; 'studio apply-effect {take} off' goes back."
                )
            } else {
                writeln!(out, "'studio apply-effect {take} on' uses it.")
            }
        }
        _ => writeln!(
            out,
            "Applying the voice effect to take '{}' ({}). The app shows the progress; add --wait to wait here.",
            j.take, j.id
        ),
    }
}

fn status(client: &mut Client, id: &str) -> io::Result<ProcessingJobStatus> {
    match client.call(&Request::ProcessingStatus(ProcessingStatusRequest {
        job: Some(id.to_owned()),
    }))? {
        Response::Processing(s) => s
            .status
            .jobs
            .into_iter()
            .find(|j| j.id == id)
            .ok_or_else(|| io::Error::other(format!("The service no longer knows job '{id}'."))),
        Response::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::other(format!("Unexpected answer: {other:?}"))),
    }
}

fn json_line(out: &mut impl Write, v: &impl serde::Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, v).map_err(io::Error::other)?;
    writeln!(out)
}

#[cfg(test)]
mod tests;
