//! End-to-end tests of `norse-voice-ctl voice-fx ...` against a fake service on a socket in a
//! temporary folder. The real service and real audio devices are never involved.

use nv_ipc::{
    Experimental, Request, Response, VERSION, VOICE_FX_OFF, VoiceFxChannel, VoiceFxEffectInfo,
    VoiceFxFault, VoiceFxStatus, recv, send,
};
use std::io::{BufReader, BufWriter};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_norse-voice-ctl")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("nv-cli-vfx-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn channel(id: &str, effect: Option<&str>, on: bool) -> VoiceFxChannel {
    VoiceFxChannel {
        channel: id.into(),
        label: format!("Mic {id}"),
        on,
        effect: effect.map(str::to_owned),
        name: effect.map(|e| e.to_uppercase()),
        amount: 50.0,
        amount_label: Some("Amount".into()),
        latency_ms: if on { 25.0 } else { 0.0 },
        ..Default::default()
    }
}

struct Fake {
    dir: TempDir,
    sock: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    seen: Arc<Mutex<Vec<Request>>>,
    channels: Arc<Mutex<Vec<VoiceFxChannel>>>,
}

impl Fake {
    /// A service with voice effects switched on (D17.58).
    fn start(initial: Vec<VoiceFxChannel>) -> Self {
        Fake::start_as(initial, true)
    }

    fn start_as(initial: Vec<VoiceFxChannel>, voice_fx: bool) -> Self {
        let dir = TempDir::new();
        let sock = dir.0.join("daemon.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let channels = Arc::new(Mutex::new(initial));
        let (stop_bg, seen_bg, ch_bg) = (stop.clone(), seen.clone(), channels.clone());
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        // Each client on its own, as the service does it.
                        let (ch, seen) = (ch_bg.clone(), seen_bg.clone());
                        thread::spawn(move || {
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut writer = BufWriter::new(stream);
                            while let Ok(Some(req)) = recv::<Request>(&mut reader) {
                                let resp = answer(&req, &ch, &seen, voice_fx);
                                if send(&mut writer, &resp).is_err() {
                                    break;
                                }
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Fake {
            dir,
            sock,
            stop,
            handle: Some(handle),
            seen,
            channels,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(bin())
            .arg("--socket")
            .arg(&self.sock)
            .args(args)
            .env_remove("XDG_RUNTIME_DIR")
            .output()
            .unwrap()
    }

    fn sets(&self) -> Vec<Request> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| matches!(r, Request::VoiceFxSet { .. }))
            .cloned()
            .collect()
    }

    fn channel(&self, id: &str) -> VoiceFxChannel {
        self.channels
            .lock()
            .unwrap()
            .iter()
            .find(|c| c.channel == id)
            .cloned()
            .unwrap()
    }

    fn hold_file(&self) -> PathBuf {
        self.dir.0.join("voice-fx-hold.json")
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn status_of(channels: &[VoiceFxChannel], filter: Option<&String>) -> VoiceFxStatus {
    VoiceFxStatus {
        channels: channels
            .iter()
            .filter(|c| filter.is_none_or(|f| &c.channel == f))
            .cloned()
            .collect(),
        available: true,
        ..Default::default()
    }
}

fn answer(
    req: &Request,
    channels: &Mutex<Vec<VoiceFxChannel>>,
    seen: &Mutex<Vec<Request>>,
    voice_fx: bool,
) -> Response {
    if let Request::Hello { .. } = req {
        return Response::Hello {
            version: VERSION,
            experimental: Experimental { voice_fx },
        };
    }
    seen.lock().unwrap().push(req.clone());
    if !voice_fx && req.is_voice_fx() {
        return Response::Error {
            message: VOICE_FX_OFF.into(),
        };
    }
    let mut chans = channels.lock().unwrap();
    match req {
        Request::VoiceFxStatus { channel } => Response::VoiceFx {
            status: status_of(&chans, channel.as_ref()),
            step_id: None,
        },
        Request::VoiceFxList => Response::VoiceFxEffects {
            effects: vec![VoiceFxEffectInfo {
                id: "robot".into(),
                name: "Robot".into(),
                description: "Metallic voice".into(),
                builtin: true,
                ..Default::default()
            }],
            params: vec![],
        },
        Request::VoiceFxSet {
            channel,
            effect,
            amount,
            on,
            ..
        } => {
            for c in chans
                .iter_mut()
                .filter(|c| channel.as_ref().is_none_or(|f| &c.channel == f))
            {
                if let Some(e) = effect {
                    // A saved effect is "custom", with its own id beside it.
                    let saved = e.starts_with("my-");
                    c.effect = Some(if saved { "custom".into() } else { e.clone() });
                    c.custom = saved.then(|| e.clone());
                    c.name = Some(e.to_uppercase());
                }
                if let Some(a) = amount {
                    c.amount = *a;
                }
                if let Some(o) = on {
                    if *o && c.effect.is_none() {
                        return Response::Error {
                            message: "Choose an effect first.".into(),
                        };
                    }
                    c.on = *o;
                    c.latency_ms = if *o { 25.0 } else { 0.0 };
                }
            }
            Response::VoiceFx {
                status: status_of(&chans, None),
                step_id: Some(1),
            }
        }
        Request::VoiceFxSave { id, .. } if id == "robot" => Response::Error {
            message: "'robot' is a ready-made effect.".into(),
        },
        Request::VoiceFxSave { .. } | Request::VoiceFxDelete { .. } => Response::VoiceFxEffects {
            effects: vec![],
            params: vec![],
        },
        Request::VoiceFxRetry => Response::VoiceFx {
            status: status_of(&chans, None),
            step_id: None,
        },
        other => Response::Error {
            message: format!("unexpected test request: {other:?}"),
        },
    }
}

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn two() -> Vec<VoiceFxChannel> {
    vec![
        channel("mic", Some("giant"), false),
        channel("pw:x", None, false),
    ]
}

#[test]
fn status_prints_per_channel_and_json() {
    let mut chans = two();
    chans[0].on = true;
    chans[0].latency_ms = 25.0;
    chans[0].fault = Some(VoiceFxFault {
        message: "Voice effect stopped. Your channel is muted.".into(),
        ..Default::default()
    });
    let f = Fake::start(chans);
    let o = f.run(&["voice-fx"]);
    assert!(o.status.success(), "{}", err(&o));
    let t = text(&o);
    assert!(
        t.contains("mic (Mic mic): GIANT, on, Amount 50, delay 25 ms"),
        "{t}"
    );
    assert!(t.contains("Fault: Voice effect stopped"), "{t}");
    assert!(t.contains("pw:x (Mic pw:x): no effect chosen"), "{t}");

    let o = f.run(&["--json", "voice-fx", "status", "--channel", "mic"]);
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["channels"].as_array().unwrap().len(), 1);
    assert_eq!(v["channels"][0]["effect"], "giant");
}

#[test]
fn list_and_json() {
    let f = Fake::start(two());
    assert!(text(&f.run(&["voice-fx", "list"])).contains("robot  Robot  Metallic voice"));
    let o = f.run(&["voice-fx", "list", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["effects"][0]["id"], "robot");
}

#[test]
fn set_chooses_and_switches_on_unless_keep_off() {
    let f = Fake::start(two());
    let o = f.run(&[
        "voice-fx",
        "set",
        "robot",
        "--amount",
        "80",
        "--channel",
        "mic",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    let c = f.channel("mic");
    assert!(c.on && c.effect.as_deref() == Some("robot") && c.amount == 80.0);

    let f = Fake::start(two());
    assert!(
        f.run(&["voice-fx", "set", "robot", "--keep-off", "--channel", "mic"])
            .status
            .success()
    );
    let c = f.channel("mic");
    assert!(!c.on && c.effect.as_deref() == Some("robot"));
    match &f.sets()[0] {
        Request::VoiceFxSet { on, .. } => assert_eq!(*on, None),
        _ => unreachable!(),
    }
}

#[test]
fn set_off_is_a_switch_off_not_an_effect() {
    let mut chans = two();
    chans[0].on = true;
    let f = Fake::start(chans);
    assert!(f.run(&["voice-fx", "set", "off"]).status.success());
    assert!(!f.channel("mic").on);
    assert_eq!(f.channel("mic").effect.as_deref(), Some("giant"));
}

#[test]
fn on_uses_the_remembered_effect_and_skips_channels_without_one() {
    let f = Fake::start(two());
    let o = f.run(&["voice-fx", "on"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(f.channel("mic").on);
    assert!(!f.channel("pw:x").on);
    assert!(text(&o).contains("pw:x: left alone, no effect chosen"));
}

#[test]
fn on_with_nothing_chosen_is_a_clear_error() {
    let f = Fake::start(vec![channel("mic", None, false)]);
    let o = f.run(&["voice-fx", "on", "--channel", "mic"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        err(&o).contains("'mic' has a voice effect chosen yet") || err(&o).contains("chosen yet"),
        "{}",
        err(&o)
    );
    assert!(err(&o).contains("voice-fx set <effect>"));
    assert!(
        f.sets().is_empty(),
        "nothing is sent when nothing can be switched on"
    );
    // With an effect given it works.
    assert!(f.run(&["voice-fx", "on", "robot"]).status.success());
    assert!(f.channel("mic").on);
}

#[test]
fn off_toggle_and_amount() {
    let f = Fake::start(two());
    assert!(f.run(&["voice-fx", "toggle"]).status.success());
    assert!(f.channel("mic").on);
    assert!(f.run(&["voice-fx", "toggle"]).status.success());
    assert!(!f.channel("mic").on);
    assert!(f.run(&["voice-fx", "toggle", "robot"]).status.success());
    assert_eq!(f.channel("mic").effect.as_deref(), Some("robot"));
    assert!(f.channel("mic").on);
    // Another effect is not "the one running": it switches to that, not off.
    assert!(f.run(&["voice-fx", "toggle", "giant"]).status.success());
    assert!(f.channel("mic").on && f.channel("mic").effect.as_deref() == Some("giant"));
    assert!(f.run(&["voice-fx", "toggle", "giant"]).status.success());
    assert!(!f.channel("mic").on);
    assert!(f.run(&["voice-fx", "amount", "20"]).status.success());
    assert_eq!(f.channel("mic").amount, 20.0);
    assert!(!f.channel("mic").on, "amount never switches on");
    assert!(f.run(&["voice-fx", "off"]).status.success());
}

#[test]
fn usage_errors_exit_2_and_service_errors_exit_1() {
    let f = Fake::start(two());
    assert_eq!(f.run(&["voice-fx", "amount", "500"]).status.code(), Some(2));
    assert_eq!(f.run(&["voice-fx", "frob"]).status.code(), Some(2));
    let o = f.run(&["voice-fx", "save", "robot", "--name", "x"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("ready-made"));
    let o = f.run(&["voice-fx", "status", "--channel", "nope"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("no mixer channel 'nope'"), "{}", err(&o));
}

#[test]
fn save_delete_retry() {
    let f = Fake::start(two());
    let o = f.run(&[
        "voice-fx",
        "save",
        "mine",
        "--name",
        "My voice",
        "--channel",
        "mic",
    ]);
    assert!(
        text(&o).contains("Saved the voice effect 'mine'"),
        "{}",
        err(&o)
    );
    assert!(text(&f.run(&["voice-fx", "delete", "mine"])).contains("Deleted"));
    assert!(f.run(&["voice-fx", "retry"]).status.success());
    assert!(
        f.seen
            .lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Request::VoiceFxSave { name, .. } if name == "My voice"))
    );
}

#[test]
fn hold_puts_back_exactly_what_was_there_including_off() {
    let f = Fake::start(vec![channel("mic", Some("giant"), false)]);
    assert!(f.run(&["voice-fx", "hold-start", "robot"]).status.success());
    let c = f.channel("mic");
    assert!(c.on && c.effect.as_deref() == Some("robot"));
    assert!(f.hold_file().exists());
    let o = f.run(&["voice-fx", "hold-stop"]);
    assert!(o.status.success(), "{}", err(&o));
    let c = f.channel("mic");
    assert!(!c.on, "off before, off after");
    assert_eq!(
        c.effect.as_deref(),
        Some("giant"),
        "the chosen effect is back too"
    );
    assert!(!f.hold_file().exists());
}

#[test]
fn hold_over_a_running_effect_goes_back_to_it() {
    let mut start = channel("mic", Some("giant"), true);
    start.amount = 30.0;
    let f = Fake::start(vec![start]);
    // A repeated key press must not make the held state look like the old one.
    assert!(f.run(&["voice-fx", "hold-start", "robot"]).status.success());
    assert!(f.run(&["voice-fx", "hold-start", "robot"]).status.success());
    assert_eq!(f.channel("mic").effect.as_deref(), Some("robot"));
    assert!(f.run(&["voice-fx", "hold-stop"]).status.success());
    let c = f.channel("mic");
    assert!(c.on && c.effect.as_deref() == Some("giant") && c.amount == 30.0);
}

#[test]
fn hold_without_an_effect_uses_the_chosen_one_and_errors_when_none() {
    let f = Fake::start(vec![channel("mic", Some("giant"), false)]);
    assert!(f.run(&["voice-fx", "hold-start"]).status.success());
    assert!(f.channel("mic").on);
    assert!(f.run(&["voice-fx", "hold-stop"]).status.success());
    assert!(!f.channel("mic").on);

    let f = Fake::start(vec![channel("mic", None, false)]);
    let o = f.run(&["voice-fx", "hold-start"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        !f.hold_file().exists(),
        "no memory of a hold that never began"
    );
    assert!(f.sets().is_empty());
}

#[test]
fn hold_stop_leaves_alone_what_the_person_changed_meanwhile() {
    let f = Fake::start(vec![channel("mic", Some("giant"), true)]);
    assert!(f.run(&["voice-fx", "hold-start", "robot"]).status.success());
    // The person picks something else in the app during the hold.
    f.channels.lock().unwrap()[0].effect = Some("echo".into());
    let o = f.run(&["voice-fx", "hold-stop"]);
    assert!(o.status.success());
    assert!(text(&o).contains("left alone"), "{}", text(&o));
    let c = f.channel("mic");
    assert!(c.on && c.effect.as_deref() == Some("echo"));
    assert!(!f.hold_file().exists());
}

#[test]
fn hold_stop_without_a_hold_does_nothing_and_succeeds() {
    let f = Fake::start(vec![channel("mic", Some("giant"), true)]);
    let o = f.run(&["voice-fx", "hold-stop"]);
    assert!(o.status.success());
    assert!(text(&o).contains("No hold in progress"));
    assert!(f.sets().is_empty());
    assert!(f.channel("mic").on);
}

#[test]
fn a_lost_release_is_ended_by_off_and_never_restored_later() {
    let f = Fake::start(vec![channel("mic", Some("giant"), false)]);
    assert!(f.run(&["voice-fx", "hold-start", "robot"]).status.success());
    // hold-stop never comes. The person switches it off, then something else is on later.
    assert!(f.run(&["voice-fx", "off"]).status.success());
    assert!(!f.hold_file().exists(), "off ends the hold");
    assert!(f.run(&["voice-fx", "on", "robot"]).status.success());
    assert!(f.run(&["voice-fx", "hold-stop"]).status.success());
    assert!(
        f.channel("mic").on,
        "a stale hold-stop does not undo a later 'on'"
    );
}

#[test]
fn hold_on_one_channel_keeps_the_other_alone() {
    let f = Fake::start(vec![
        channel("a", Some("giant"), false),
        channel("b", Some("giant"), false),
    ]);
    assert!(
        f.run(&["voice-fx", "hold-start", "--channel", "a"])
            .status
            .success()
    );
    assert!(f.channel("a").on && !f.channel("b").on);
    assert!(
        f.run(&["voice-fx", "hold-start", "--channel", "b"])
            .status
            .success()
    );
    assert!(
        f.run(&["voice-fx", "hold-stop", "--channel", "a"])
            .status
            .success()
    );
    assert!(!f.channel("a").on && f.channel("b").on);
    assert!(f.hold_file().exists());
    assert!(f.run(&["voice-fx", "hold-stop"]).status.success());
    assert!(!f.channel("b").on);
}

/// A very quick tap: the key's release program runs before the press program has begun.
#[test]
fn a_quick_tap_never_leaves_the_effect_on() {
    for ms in [0u64, 5, 40, 120] {
        let f = Fake::start(vec![channel("mic", Some("giant"), false)]);
        thread::scope(|s| {
            let stop = s.spawn(|| f.run(&["voice-fx", "hold-stop"]));
            thread::sleep(Duration::from_millis(ms));
            let start = s.spawn(|| f.run(&["voice-fx", "hold-start", "robot"]));
            assert!(start.join().unwrap().status.success());
            assert!(stop.join().unwrap().status.success());
        });
        let c = f.channel("mic");
        assert!(!c.on, "{ms} ms: the effect was left on");
        assert_eq!(c.effect.as_deref(), Some("giant"));
        assert!(!f.hold_file().exists());
    }
}

/// Your own saved effect works in hold and toggle like a ready-made one.
#[test]
fn hold_and_toggle_know_a_saved_effect() {
    let f = Fake::start(vec![channel("mic", Some("giant"), false)]);
    assert!(
        f.run(&["voice-fx", "hold-start", "my-bot"])
            .status
            .success()
    );
    assert!(
        f.run(&["voice-fx", "hold-start", "my-bot"])
            .status
            .success()
    );
    assert!(f.channel("mic").on);
    assert!(f.run(&["voice-fx", "hold-stop"]).status.success());
    let c = f.channel("mic");
    assert!(!c.on && c.effect.as_deref() == Some("giant"), "{c:?}");
    assert!(f.run(&["voice-fx", "toggle", "my-bot"]).status.success());
    assert!(f.channel("mic").on);
    assert!(f.run(&["voice-fx", "toggle", "my-bot"]).status.success());
    assert!(!f.channel("mic").on, "the second press switches it off");
}

#[test]
fn the_help_has_voice_effects_only_when_the_service_has_them_on() {
    let without_service = |args: &[&str]| {
        Command::new(bin())
            .args(args)
            .env_remove("XDG_RUNTIME_DIR")
            .output()
            .unwrap()
    };
    let (on, off) = (Fake::start(two()), Fake::start_as(two(), false));
    let o = on.run(&["voice-fx", "--help"]);
    assert!(o.status.success() && text(&o).contains("hold-stop"));
    assert!(text(&on.run(&["--help"])).contains("voice-fx <subcommand>"));
    assert!(text(&on.run(&["studio", "--help"])).contains("apply-effect <take>"));
    // Off, or no service to ask: the rest of the help is there, and nothing about effects.
    for o in [
        off.run(&["--help"]),
        off.run(&["studio", "--help"]),
        without_service(&["--help"]),
        without_service(&["studio", "--help"]),
    ] {
        let t = text(&o);
        assert!(o.status.success() && t.contains("chapters <take>"), "{t}");
        assert!(!t.contains("voice-fx") && !t.contains("ffect"), "{t}");
    }
    for o in [
        off.run(&["voice-fx", "--help"]),
        without_service(&["voice-fx", "--help"]),
    ] {
        assert_eq!(o.status.code(), Some(1));
        assert!(text(&o).is_empty());
        assert!(err(&o).contains("not part of this version"), "{}", err(&o));
    }
}

#[test]
fn switched_off_every_command_is_refused_in_plain_words() {
    let f = Fake::start_as(two(), false);
    for args in [
        &["voice-fx"][..],
        &["voice-fx", "list"],
        &["voice-fx", "set", "robot"],
        &["voice-fx", "on"],
        &["voice-fx", "off"],
        &["voice-fx", "toggle", "robot"],
        &["voice-fx", "amount", "20"],
        &["voice-fx", "hold-start", "robot"],
        &["voice-fx", "save", "mine", "--name", "Mine"],
        &["voice-fx", "delete", "mine"],
        &["voice-fx", "retry"],
        &["studio", "apply-effect", "take-1", "robot"],
    ] {
        let o = f.run(args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert!(err(&o).contains(VOICE_FX_OFF), "{args:?}: {}", err(&o));
    }
    assert!(!f.hold_file().exists(), "no hold is left behind");
    assert_eq!(f.channel("mic").effect.as_deref(), Some("giant"));
}
