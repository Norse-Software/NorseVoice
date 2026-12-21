//! `check_for_updates` (D17.59): the assistant can see whether there is a newer version. It can
//! never install one or change whether Norse Voice checks by itself; there is no tool for that.
//!
//! An assistant is not a button press, so its call never causes a request the person has not
//! already agreed to: with automatic checks on it may be the one check of the day, and otherwise
//! it answers from what the last check found.

use crate::NorseVoiceMcp;
use crate::tools::{Args, ok_json, read_only, tool};
use nv_update::prefs::Prefs;
use nv_update::{Config, Install, Version, release_page, releases_page};
use rmcp::model::{CallToolResult, Tool};
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

/// Where the answer comes from.
#[derive(Clone)]
pub struct Updates {
    /// Repository and running version.
    pub cfg: Config,
    /// The person's answer and what the last check found.
    pub prefs: Prefs,
    /// What this copy is.
    pub install: fn() -> Install,
}

impl Updates {
    /// The person's own files and GitHub.
    pub(crate) fn standard() -> Updates {
        Updates {
            cfg: Config::standard(),
            prefs: Prefs::standard(),
            install: nv_update::detect::this_copy,
        }
    }
}

pub(crate) fn tool_list() -> Vec<Tool> {
    vec![tool(
        "check_for_updates",
        "Read whether there is a newer version of Norse Voice: the running version, the newest \
         one seen, when that was checked, the release page and how this copy is installed. If the \
         person allowed automatic checks and none was made in the last day, this makes that one \
         check (a request to GitHub that says nothing about the person or the computer); \
         otherwise it answers from the last check. Installing, and turning automatic checks on or \
         off, is only done by the person in Norse Voice (Settings, Updates); there is no tool for \
         it. Tell the person about a new version; do not try to install it yourself.",
        json!({ "type": "object", "properties": {} }),
        read_only().open_world(true),
    )]
}

pub(crate) fn call(
    server: &NorseVoiceMcp,
    name: &str,
    _args: &Args,
) -> Option<Result<CallToolResult, String>> {
    (name == "check_for_updates").then(|| Ok(check(&server.updates())))
}

fn check(u: &Updates) -> CallToolResult {
    let made = u.prefs.daily_check(&u.cfg, SystemTime::now());
    let mut v = match &made {
        Some(Ok(c)) => nv_update::answer(c, (u.install)()),
        _ => {
            let latest = u.prefs.latest();
            let new = u.prefs.found(&u.cfg.current).is_some();
            let install = (u.install)();
            json!({
                "current": Version::parse(&u.cfg.current).map(|v| v.to_string()),
                "latest": latest.as_ref().map(Version::to_string),
                "update_available": latest.as_ref().map(|_| new),
                "release_page": latest.as_ref().map_or_else(releases_page, release_page),
                "installed_as": install.code(),
                "can_install": new && install.format().is_some(),
            })
        }
    };
    let auto = u.prefs.auto();
    v["automatic_checks"] = json!(auto);
    v["checked_seconds_ago"] = json!(
        u.prefs
            .last_check()
            .filter(|t| *t > UNIX_EPOCH)
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .map(|d| d.as_secs())
    );
    if let Some(Err(e)) = &made {
        v["error"] = json!(e.to_string());
    }
    v["note"] = json!(if auto == Some(true) {
        "Only the person installs updates, in Norse Voice under Settings, Updates."
    } else {
        "Automatic checks are off, so nothing was asked of GitHub now. The person can press Check \
         for updates in Norse Voice under Settings, Updates, and installs updates there."
    });
    ok_json(&v)
}
