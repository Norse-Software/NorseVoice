//! Soundboard hits taken out of a take's mix after the recording, and put back
//! (`StudioSoundboardHitsEdit`). Non-destructive: the service makes a new version of the mix.

use crate::NorseVoiceMcp;
use crate::script::ensure_not_recording_or_paused;
use crate::tools::{Args, Conn, missing, ok_json, str_arg, tool, unexpected, write};
use nv_ipc::{Request, Response, StudioCaller};
use rmcp::model::{CallToolResult, Tool};
use serde_json::{Value as J, json};

/// The most hits one call may change.
const MAX_HITS: usize = 50;

pub(crate) fn tool_list() -> Vec<Tool> {
    let schema = |what: &str| {
        json!({
            "type": "object",
            "properties": {
                "take": { "type": "string", "description": "Take id of a stopped take." },
                "hits": {
                    "type": "array",
                    "items": { "type": "integer", "minimum": 1 },
                    "minItems": 1,
                    "maxItems": MAX_HITS,
                    "description": what
                }
            },
            "required": ["take", "hits"]
        })
    };
    vec![
        tool(
            "remove_soundboard_hit",
            "Take soundboard sounds that were played by mistake out of a stopped take's mix. \
             Non-destructive: Mix.wav and Soundboard.wav stay as recorded; Norse Voice makes a \
             new version of the mix without the hits (the hit's own samples from Soundboard.wav \
             are taken back out at the level they were mixed at) and uses it for playback and \
             the Edited and Enhanced exports. The hits stay listed with removed = true and can \
             be put back with restore_soundboard_hit. The answer says how exactly each hit could \
             be taken out (a faint trace can remain where the mix limiter acted, and a sound \
             played at the same moment is taken out there too). Needs the take's Soundboard \
             track. Blocked while recording or paused; counts towards the write limit.",
            schema("Hit numbers from list_soundboard_hits (\"hit\", from 1)."),
            write(),
        ),
        tool(
            "restore_soundboard_hit",
            "Put soundboard hits that were taken out with remove_soundboard_hit back into the \
             take's mix (a new version of the mix; with no hits removed the recording itself is \
             used again). Blocked while recording or paused; counts towards the write limit.",
            schema("Hit numbers from list_soundboard_hits (\"hit\", from 1)."),
            write(),
        ),
    ]
}

pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    args: &Args,
) -> Option<Result<CallToolResult, String>> {
    match name {
        "remove_soundboard_hit" => Some(change(server, args, true)),
        "restore_soundboard_hit" => Some(change(server, args, false)),
        _ => None,
    }
}

/// The hit numbers (from 1) in `args`, as places from 0.
fn hit_numbers(args: &Args) -> Result<Vec<u32>, String> {
    let Some(v) = args.get("hits") else {
        return Err(missing("hits"));
    };
    let list = match v {
        J::Array(a) => a.clone(),
        J::Number(_) => vec![v.clone()],
        _ => return Err("The argument \"hits\" must be a list of hit numbers.".into()),
    };
    if list.is_empty() {
        return Err("The argument \"hits\" is empty; give at least one hit number.".into());
    }
    if list.len() > MAX_HITS {
        return Err(format!(
            "At most {MAX_HITS} hits can be changed in one call."
        ));
    }
    let mut out = Vec::with_capacity(list.len());
    for n in list {
        match n.as_u64() {
            Some(n) if (1..=u64::from(u32::MAX)).contains(&n) => out.push((n - 1) as u32),
            _ => {
                return Err(
                    "Hit numbers are whole numbers from 1, as list_soundboard_hits gives them."
                        .into(),
                );
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn change(server: &NorseVoiceMcp, args: &Args, remove: bool) -> Result<CallToolResult, String> {
    let take = str_arg(args, "take")?;
    let hits = hit_numbers(args)?;
    let mut c = Conn::open(server)?;
    ensure_not_recording_or_paused(
        &mut c,
        if remove {
            "remove soundboard hits from the mix"
        } else {
            "restore soundboard hits to the mix"
        },
    )?;
    server.take_write()?;
    let (remove_list, restore_list) = if remove {
        (hits.clone(), Vec::new())
    } else {
        (Vec::new(), hits.clone())
    };
    let note = match c.call(&Request::StudioSoundboardHitsEdit {
        take: take.to_owned(),
        remove: remove_list,
        restore: restore_list,
        undo: false,
        wait: true,
        by: StudioCaller::Agent,
    })? {
        Response::StudioSoundboardHitsJob { note, .. } => note.unwrap_or_default(),
        other => return Err(unexpected(&other)),
    };
    let removed: Vec<usize> = match c.call(&Request::StudioListSoundboardHits {
        take: take.to_owned(),
    })? {
        Response::StudioSoundboardHits { hits, .. } => hits
            .iter()
            .enumerate()
            .filter(|(_, h)| h.removed)
            .map(|(i, _)| i + 1)
            .collect(),
        other => return Err(unexpected(&other)),
    };
    Ok(ok_json(&json!({
        "take": take,
        "changed": hits.iter().map(|i| i + 1).collect::<Vec<_>>(),
        "removed_now": removed,
        "note": note,
    })))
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
    fn hit_numbers_are_from_1_and_checked() {
        assert_eq!(
            hit_numbers(&args(json!({ "hits": [3, 1, 3] }))).unwrap(),
            vec![0, 2]
        );
        assert_eq!(hit_numbers(&args(json!({ "hits": 2 }))).unwrap(), vec![1]);
        for bad in [
            json!({}),
            json!({ "hits": [] }),
            json!({ "hits": [0] }),
            json!({ "hits": [-1] }),
            json!({ "hits": ["1"] }),
            json!({ "hits": "1" }),
            json!({ "hits": (1..=51).collect::<Vec<_>>() }),
        ] {
            assert!(hit_numbers(&args(bad.clone())).is_err(), "{bad}");
        }
    }
}
