//! `norse-voice-ctl` against a real `norse-voiced` (simulated devices): devices, get, set, save,
//! apply and watch, through the actual binaries.

mod common;

use common::{Daemon, Temp, binary};
use serde_json::Value as J;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// Runs the CLI with `--socket` and returns (success, stdout, stderr).
fn ctl(bin: &Path, temp: &Temp, args: &[&str]) -> (bool, String, String) {
    let mut c = Command::new(bin);
    c.arg("--socket").arg(temp.socket()).args(args);
    temp.apply_env(&mut c);
    let out = c.output().expect("run norse-voice-ctl");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn ok(bin: &Path, temp: &Temp, args: &[&str]) -> String {
    let (success, out, err) = ctl(bin, temp, args);
    assert!(success, "{args:?} failed: {err}");
    out
}

#[test]
fn the_cli_drives_the_service_end_to_end() {
    let (Some(daemon_bin), Some(bin)) = (binary("norse-voiced"), binary("norse-voice-ctl")) else {
        return;
    };
    let temp = Temp::new();
    let _daemon = Daemon::start(&daemon_bin, &temp);
    let pod = "sim-podmic-usb";

    // devices
    let text = ok(&bin, &temp, &["devices"]);
    assert!(
        text.contains(pod) && text.contains("sim-wireless-micro"),
        "{text}"
    );
    let json: J = serde_json::from_str(ok(&bin, &temp, &["--json", "devices"]).trim()).unwrap();
    assert_eq!(json.as_array().unwrap().len(), 2);

    // get and set, with the read-back
    assert_eq!(ok(&bin, &temp, &["get", pod, "input.gain"]).trim(), "40");
    let text = ok(&bin, &temp, &["set", pod, "input.gain", "46"]);
    assert!(text.contains("46") && text.contains("read back"), "{text}");
    assert_eq!(ok(&bin, &temp, &["get", pod, "input.gain"]).trim(), "46");

    // A value outside the range is refused before anything is sent, and the error says what to do.
    let (success, _, err) = ctl(&bin, &temp, &["set", pod, "input.gain", "400"]);
    assert!(!success);
    assert!(err.contains("outside the range"), "{err}");
    assert_eq!(ok(&bin, &temp, &["get", pod, "input.gain"]).trim(), "46");

    // The Wireless Micro has no compressor (D4).
    let (success, _, err) = ctl(
        &bin,
        &temp,
        &["set", "sim-wireless-micro", "comp.enabled", "on"],
    );
    assert!(
        !success,
        "a Wireless Micro must not take compressor settings"
    );
    assert!(!err.is_empty());

    // save, then change, then apply brings the saved value back
    let text = ok(&bin, &temp, &["save", pod, "It voice"]);
    assert!(text.contains("It voice"), "{text}");
    assert!(ok(&bin, &temp, &["profiles"]).contains("It voice"));
    ok(&bin, &temp, &["set", pod, "input.gain", "50"]);
    let text = ok(&bin, &temp, &["apply", pod, "It voice"]);
    assert!(text.contains("Applied 'It voice'"), "{text}");
    assert_eq!(ok(&bin, &temp, &["get", pod, "input.gain"]).trim(), "46");
}

#[test]
fn the_cli_sets_the_default_profile_and_deletes_profiles() {
    let (Some(daemon_bin), Some(bin)) = (binary("norse-voiced"), binary("norse-voice-ctl")) else {
        return;
    };
    let temp = Temp::new();
    let _daemon = Daemon::start(&daemon_bin, &temp);
    let pod = "sim-podmic-usb";
    let config = temp.0.join("config/norse-voice/config.toml");

    ok(&bin, &temp, &["save", pod, "Morning"]);
    // A device id gives its model.
    let text = ok(&bin, &temp, &["default", pod, "Morning"]);
    assert!(text.contains("default profile for podmic-usb"), "{text}");
    assert!(
        ok(&bin, &temp, &["profiles"]).contains("Morning  (for podmic-usb, default)"),
        "the list marks the default"
    );
    let cfg = std::fs::read_to_string(&config).unwrap();
    assert!(
        cfg.contains("[default-profile]") && cfg.contains("Morning"),
        "{cfg}"
    );
    // A model key works too, and --none clears it.
    let text = ok(&bin, &temp, &["default", "podmic-usb", "--none"]);
    assert!(text.contains("No default profile"), "{text}");
    assert!(
        !std::fs::read_to_string(&config)
            .unwrap()
            .contains("Morning")
    );
    let json: J =
        serde_json::from_str(ok(&bin, &temp, &["--json", "default", pod, "Morning"]).trim())
            .unwrap();
    assert_eq!(json["default"], "Morning");

    // A profile of another model is refused with the reason.
    let (success, _, err) = ctl(&bin, &temp, &["default", "sim-wireless-micro", "Morning"]);
    assert!(!success);
    assert!(err.contains("is for the podmic-usb model"), "{err}");

    // delete: the file goes, the default with it, and a second delete says so.
    let text = ok(&bin, &temp, &["delete", "Morning"]);
    assert!(text.contains("Deleted profile 'Morning'"), "{text}");
    assert!(ok(&bin, &temp, &["profiles"]).contains("No saved profiles"));
    assert!(
        !std::fs::read_to_string(&config)
            .unwrap()
            .contains("Morning")
    );
    let (success, _, err) = ctl(&bin, &temp, &["delete", "Morning"]);
    assert!(!success);
    assert!(err.contains("nothing was deleted"), "{err}");
}

#[test]
fn devices_says_why_a_device_is_not_controllable() {
    let (Some(daemon_bin), Some(bin)) = (binary("norse-voiced"), binary("norse-voice-ctl")) else {
        return;
    };
    let temp = Temp::new();
    // A PodMic USB on the (fake) bus. The test service has a fake --usb-root and no hidraw root,
    // so it runs without hardware and only lists it.
    let port = temp.0.join("usb/3-2");
    std::fs::create_dir_all(&port).unwrap();
    std::fs::write(port.join("idVendor"), "19f7\n").unwrap();
    std::fs::write(port.join("idProduct"), "004a\n").unwrap();
    std::fs::write(port.join("bcdDevice"), "0119\n").unwrap();
    let _daemon = Daemon::start(&daemon_bin, &temp);
    let text = ok(&bin, &temp, &["devices"]);
    assert!(text.contains("usb-3-2"), "{text}");
    assert!(text.contains("[detected, not controllable]"), "{text}");
    assert!(
        text.contains("without --no-hardware"),
        "the reason and what to do: {text}"
    );
    let json: J = serde_json::from_str(ok(&bin, &temp, &["--json", "devices"]).trim()).unwrap();
    let real = json
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == "usb-3-2")
        .unwrap();
    assert!(real["reason"].as_str().is_some_and(|r| !r.is_empty()));
}

#[test]
fn watch_prints_a_change_as_it_happens() {
    let (Some(daemon_bin), Some(bin)) = (binary("norse-voiced"), binary("norse-voice-ctl")) else {
        return;
    };
    let temp = Temp::new();
    let _daemon = Daemon::start(&daemon_bin, &temp);

    let mut c = Command::new(&bin);
    c.arg("--socket")
        .arg(temp.socket())
        .args(["--json", "watch"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    temp.apply_env(&mut c);
    let mut child = c.spawn().expect("start watch");
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    // The subscription is open once a change made now is reported; retry the change until the
    // line shows up (the watcher may still be starting).
    let mut seen = None;
    for step in 0..20 {
        let value = if step % 2 == 0 { "44" } else { "45" };
        ok(&bin, &temp, &["set", "sim-podmic-usb", "input.gain", value]);
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(500)) {
            seen = Some(line);
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let line = seen.expect("watch printed nothing for a gain change");
    let event: J = serde_json::from_str(&line).unwrap();
    assert!(line.contains("input.gain"), "{event}");
}
