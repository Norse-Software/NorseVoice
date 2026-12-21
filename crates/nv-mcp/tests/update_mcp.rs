//! `check_for_updates` against a made-up GitHub on 127.0.0.1: no request without the person's
//! yes, at most one a day with it, and no tool that installs or changes the answer.
#![cfg(debug_assertions)]

#[path = "../../nv-update/tests/common/mod.rs"]
mod common;

use common::{Key, NEW, NOW, Release, Server};
use nv_mcp::{NorseVoiceMcp, Updates};
use nv_update::Install;
use nv_update::prefs::Prefs;
use serde_json::{Map, Value as J};

fn world(d: &tempfile::TempDir) -> (Server, Updates) {
    let (s, key) = (Server::start(), Key::new(3));
    s.publish(&Release::new(NEW, &key));
    let u = Updates {
        cfg: s.config(&key),
        prefs: Prefs {
            settings: Some(d.path().join("app.toml")),
            state: Some(d.path().join("updates.toml")),
        },
        install: || Install::SOURCE,
    };
    (s, u)
}

fn ask(u: &Updates) -> J {
    let server = NorseVoiceMcp::with_updates(u.clone());
    let r = server.call_tool_blocking("check_for_updates", Some(&Map::new()));
    assert_ne!(r.is_error, Some(true));
    let v = serde_json::to_value(&r).unwrap();
    serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
fn an_assistant_causes_no_request_without_the_persons_yes() {
    let d = tempfile::tempdir().unwrap();
    let (s, u) = world(&d);
    let v = ask(&u);
    assert_eq!(v["current"], NOW);
    assert_eq!((&v["latest"], &v["update_available"]), (&J::Null, &J::Null));
    assert_eq!(v["automatic_checks"], J::Null);
    u.prefs.set_auto(false).unwrap();
    assert_eq!(ask(&u)["automatic_checks"], false);
    assert_eq!(s.requests(), 0);
    // What the person's own check found is told.
    nv_update::job::asked(&u.cfg, &u.prefs).unwrap();
    let v = ask(&u);
    assert_eq!(
        (&v["latest"], &v["update_available"]),
        (&NEW.into(), &true.into())
    );
    assert!(v["checked_seconds_ago"].as_u64().unwrap() < 60);
    assert_eq!(s.requests(), 1);
}

#[test]
fn with_a_yes_it_makes_the_one_check_of_the_day() {
    let d = tempfile::tempdir().unwrap();
    let (s, u) = world(&d);
    u.prefs.set_auto(true).unwrap();
    let v = ask(&u);
    assert_eq!(v["update_available"], true);
    assert!(v["notes"].as_str().unwrap().contains("Better sound"));
    assert_eq!(v["can_install"], false);
    let page = v["release_page"].as_str().unwrap();
    assert!(page.starts_with("https://github.com/Norse-Software/NorseVoice/"));
    for _ in 0..5 {
        assert_eq!(ask(&u)["latest"], NEW);
    }
    assert_eq!(s.requests(), 1);
}

#[test]
fn a_failed_check_is_said_and_not_repeated() {
    let d = tempfile::tempdir().unwrap();
    let (s, u) = world(&d);
    s.put("/repos/x/y/releases?per_page=30", 403, "");
    u.prefs.set_auto(true).unwrap();
    assert!(
        ask(&u)["error"]
            .as_str()
            .unwrap()
            .contains("too many requests")
    );
    assert!(ask(&u).get("error").is_none());
    assert_eq!(s.requests(), 1);
}

#[test]
fn no_tool_installs_or_changes_the_setting() {
    let about: Vec<_> = nv_mcp::tool_list()
        .into_iter()
        .filter(|t| t.name.contains("update") || t.name.contains("install"))
        .collect();
    assert_eq!(about.len(), 1);
    let t = serde_json::to_value(&about[0]).unwrap();
    assert_eq!(t["name"], "check_for_updates");
    assert_eq!(t["annotations"]["readOnlyHint"], true);
    assert_eq!(t["inputSchema"]["properties"], serde_json::json!({}));
}
