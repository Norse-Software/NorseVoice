//! Voice effects and "Norse Voice Mix" through the real binaries (D17.54, D17.56): `norse-voiced`
//! with `norse-voice-engine --audio-fake`, driven over the socket as the app and as the assistant.
//!
//! * A whole take from start to stop with a live effect: what `take.toml` says matches what is
//!   heard, the raw track is the plain voice, and a continued take keeps its earlier notes.
//! * "Apply voice effect…" on that continued take in the real worker.
//! * Faults: muted at once in the recording, the assistant cannot lift it, and the tripped fuse
//!   refuses the assistant and the person alike until "Try again".
//! * The engine crashes: the source and the effect come back. The service restarts: the source
//!   comes back, the effect is off but remembered.
//!
//! Made-up audio only (a 310 Hz sine). No PipeWire, no USB, no logind.

mod common;

use common::{Temp, binary};
use nv_ipc::{
    Client, ProcessingJobSpec, ProcessingStartRequest, ProcessingState, ProcessingStatusRequest,
    Request, Response, StudioCaller, VoiceFxApply, VoiceFxChannel, VoiceFxStatus, VoiceMixStatus,
};
use nv_record::{Journal, VoiceFxUse, read_voice_fx_uses};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const HZ: f64 = 310.0;
const FAKE: &str = "signal=sine,hz=310,level=-20,channels=2,layout=merged";
const MIC: &str = "sim-podmic-usb";
const RATE: u64 = 48_000;

struct Service {
    child: Child,
    socket: PathBuf,
}

impl Service {
    fn start(temp: &Temp, engine: &Path) -> Option<Service> {
        let (daemon, worker) = (binary("norse-voiced")?, binary("norse-voice-enhance")?);
        // Voice effects are hidden unless this is on (D17.58). Kept as it is on a restart.
        let config = temp.0.join("config/norse-voice/config.toml");
        if !config.exists() {
            fs::write(&config, "[experimental]\nvoice_fx = true\n").unwrap();
        }
        let mut c = Command::new(daemon);
        c.args(["--sim", "podmic-usb", "--no-hardware", "--socket"])
            .arg(temp.socket())
            .arg("--usb-root")
            .arg(temp.0.join("usb"))
            .arg("--engine")
            .arg(engine)
            .args(["--audio-fake", FAKE])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        temp.apply_env(&mut c);
        c.env("XDG_DATA_HOME", temp.0.join("data"))
            .env("XDG_MUSIC_DIR", temp.0.join("music"))
            .env("NV_LOGIND_BUS", "off")
            .env("NV_PROCESSING_FAKE", "1")
            .env("NV_PROCESSING_IDLE_SECS", "1")
            .env("NV_MODELS_DIR", temp.0.join("models"))
            .env("NV_ENHANCE_BIN", worker);
        let s = Service {
            child: c.spawn().expect("start norse-voiced"),
            socket: temp.socket(),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while Client::connect_to(&s.socket, "probe").is_err() {
            assert!(Instant::now() < deadline, "norse-voiced did not answer");
            std::thread::sleep(Duration::from_millis(20));
        }
        Some(s)
    }

    fn client(&self, name: &str) -> Client {
        Client::connect_to(&self.socket, name).unwrap()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn set(effect: Option<&str>, amount: Option<f32>, on: Option<bool>) -> Request {
    Request::VoiceFxSet {
        channel: Some(MIC.into()),
        effect: effect.map(str::to_owned),
        amount,
        params: BTreeMap::new(),
        on,
        by: StudioCaller::User,
    }
}

fn fx(r: Response) -> VoiceFxStatus {
    match r {
        Response::VoiceFx { status, .. } => status,
        other => panic!("{other:?}"),
    }
}

fn refused(r: Response) -> String {
    match r {
        Response::Error { message } => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn channel(c: &mut Client) -> VoiceFxChannel {
    let s = fx(c.call(&Request::VoiceFxStatus { channel: None }).unwrap());
    s.channels.into_iter().find(|c| c.channel == MIC).unwrap()
}

fn mix(c: &mut Client, on: Option<bool>) -> VoiceMixStatus {
    let r = on.map_or(Request::VoiceMixStatus, |on| Request::VoiceMixSet { on });
    match c.call(&r).unwrap() {
        Response::VoiceMix { status } => status,
        other => panic!("{other:?}"),
    }
}

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ok() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits until the recording is at `frames`, and gives where it is.
fn reach(c: &mut Client, frames: u64) -> u64 {
    let mut at = 0;
    until("the recording goes on", || {
        let Response::StudioStatus { status } = c.call(&Request::StudioStatus).unwrap() else {
            panic!("no status");
        };
        at = status.position_frames;
        at >= frames
    });
    at
}

fn record(c: &mut Client, r: &Request) -> (String, PathBuf) {
    match c.call(r).unwrap() {
        Response::StudioTransport { status } => (status.take_id.unwrap(), status.take_dir.unwrap()),
        other => panic!("{other:?}"),
    }
}

fn start(name: &str) -> Request {
    Request::StudioStart {
        name: Some(name.into()),
        sources: vec![MIC.into()],
        count_in_secs: None,
        by: StudioCaller::User,
        confirm_token: None,
    }
}

fn stop(c: &mut Client) {
    let r = c.call(&Request::StudioStop {
        by: StudioCaller::User,
    });
    assert!(matches!(r, Ok(Response::StudioTransport { .. })), "{r:?}");
}

/// The first channel of a WAV file.
fn samples(path: &Path) -> Vec<f64> {
    let mut r = hound::WavReader::open(path).unwrap();
    let spec = r.spec();
    let step = usize::from(spec.channels);
    match spec.sample_format {
        hound::SampleFormat::Float => r
            .samples::<f32>()
            .step_by(step)
            .map(|s| f64::from(s.unwrap()))
            .collect(),
        hound::SampleFormat::Int => {
            let full = f64::from(1u32 << (spec.bits_per_sample - 1));
            r.samples::<i32>()
                .step_by(step)
                .map(|s| f64::from(s.unwrap()) / full)
                .collect()
        }
    }
}

/// How much of `x[from..to]` is not the sine the microphone "hears" (0 is all sine), and its rms.
/// Measured over whole tenths of a second (31 whole waves), or a pure sine would not fit.
fn not_the_voice(x: &[f64], from: u64, to: u64) -> (f64, f64) {
    let len = (to - from) / 4800 * 4800;
    assert!(len > 0, "{from}..{to}");
    let part = &x[from as usize..(from + len) as usize];
    let w = std::f64::consts::TAU * HZ / RATE as f64;
    let (mut a, mut b, mut e) = (0.0, 0.0, 0.0);
    for (n, s) in part.iter().enumerate() {
        a += s * (w * n as f64).sin();
        b += s * (w * n as f64).cos();
        e += s * s;
    }
    let n = part.len() as f64;
    let sine = 2.0 * (a * a + b * b) / n;
    (((e - sine).max(0.0) / e.max(1e-12)).sqrt(), (e / n).sqrt())
}

fn raw_and_mix(dir: &Path) -> (PathBuf, PathBuf) {
    let j = Journal::read(dir).unwrap();
    let raw = j.tracks.iter().find(|t| t.name != "Mix").unwrap();
    (dir.join(&raw.file), dir.join("Mix.wav"))
}

#[test]
fn a_whole_take_with_live_effects_continued_and_an_effect_applied_afterwards() {
    let Some(engine) = binary("norse-voice-engine") else {
        return;
    };
    let temp = Temp::new();
    let Some(svc) = Service::start(&temp, &engine) else {
        return;
    };
    let (mut app, mut mcp) = (svc.client("app"), svc.client("mcp"));

    fx(app
        .call(&set(Some("robot"), Some(50.0), Some(true)))
        .unwrap());
    let (take, dir) = record(&mut app, &start("Fx"));
    assert!(dir.starts_with(&temp.0), "{}", dir.display());
    reach(&mut app, RATE * 3 / 2);
    // The assistant may not touch it while recording, except to switch it off.
    for r in [
        set(Some("giant"), None, Some(true)),
        set(None, Some(90.0), None),
        Request::StudioMixerUndo { by: None },
    ] {
        refused(mcp.call(&r).unwrap());
    }
    fx(app.call(&set(Some("megaphone"), None, None)).unwrap());
    reach(&mut app, RATE * 3);
    let s = fx(mcp.call(&set(None, None, Some(false))).unwrap());
    assert!(!s.channels[0].on);
    refused(mcp.call(&Request::StudioMixerUndo { by: None }).unwrap());
    assert!(!channel(&mut app).on);
    let end = reach(&mut app, RATE * 9 / 2);
    stop(&mut app);

    let uses = read_voice_fx_uses(&dir);
    let brief = |u: &VoiceFxUse| (u.effect.clone(), u.amount, u.latency_frames);
    assert_eq!(uses.len(), 2, "{uses:?}");
    assert_eq!(brief(&uses[0]), ("robot".into(), 50, 1200));
    assert_eq!(brief(&uses[1]), ("megaphone".into(), 50, 1200));
    assert_eq!(uses[0].frame, 0);
    assert_eq!(
        uses[0].end_frame,
        Some(uses[1].frame),
        "one after the other"
    );
    let (changed, off) = (uses[1].frame, uses[1].end_frame.unwrap());
    assert!(changed >= RATE * 3 / 2 && off >= RATE * 3 && off < end);

    // What is heard matches the notes; the raw track is the plain voice all the way.
    let (raw, mix_file) = raw_and_mix(&dir);
    let (r, m) = (samples(&raw), samples(&mix_file));
    let frames = r.len() as u64;
    assert_eq!(m.len() as u64, frames);
    let slack = RATE / 4;
    for at in (4800..frames - 4800).step_by(4800) {
        let (odd, level) = not_the_voice(&r, at, at + 4800);
        assert!(odd < 0.01 && level > 0.05, "raw at {at}: {odd} {level}");
    }
    assert!(not_the_voice(&m, slack, changed - slack).0 > 0.2, "robot");
    let (odd, level) = not_the_voice(&m, off + slack, frames);
    assert!(odd < 0.01 && level > 0.04, "plain after off: {odd} {level}");
    // A megaphone has little bass: the low tone is much weaker, and a little rough.
    let (odd, weak) = not_the_voice(&m, changed + slack, off - slack);
    assert!(odd > 0.03 && weak < level / 2.0, "megaphone: {odd} {weak}");

    // Continue the take with an effect on: its earlier notes stay, the new one starts there.
    fx(app.call(&set(Some("robot"), None, Some(true))).unwrap());
    let (again, _) = record(
        &mut app,
        &Request::StudioContinueTake {
            take: take.clone(),
            allow_edited: false,
            by: StudioCaller::User,
            confirm_token: None,
        },
    );
    assert_eq!(again, take);
    refused(mcp.call(&set(None, Some(10.0), None)).unwrap());
    reach(&mut app, frames + RATE);
    stop(&mut app);
    let all = read_voice_fx_uses(&dir);
    assert_eq!(all.len(), 3, "{all:?}");
    assert_eq!(all[..2], uses[..]);
    assert_eq!((all[2].effect.as_str(), all[2].frame), ("robot", frames));
    let (r, m) = (samples(&raw), samples(&mix_file));
    let total = r.len() as u64;
    assert_eq!(all[2].end_frame, Some(total));
    assert!(not_the_voice(&r, frames + slack, total).0 < 0.01);
    assert!(not_the_voice(&m, frames + slack, total).0 > 0.2);

    // Apply another effect afterwards: made from raw, as long as the take, the recording kept.
    let before = (fs::read(&raw).unwrap(), fs::read(&mix_file).unwrap());
    let job = match app
        .call(&Request::ProcessingStart(ProcessingStartRequest {
            job: ProcessingJobSpec::VoiceFx(VoiceFxApply {
                take,
                tracks: Vec::new(),
                effect: "robot".into(),
                amount: None,
                voice_settings: true,
                select: true,
                preview: None,
            }),
            by: StudioCaller::User,
        }))
        .unwrap()
    {
        Response::ProcessingJob(r) => r.job.id,
        other => panic!("{other:?}"),
    };
    until("the job ends", || {
        let r = app.call(&Request::ProcessingStatus(ProcessingStatusRequest {
            job: Some(job.clone()),
        }));
        let Ok(Response::Processing(r)) = r else {
            panic!("{r:?}");
        };
        let j = &r.status.jobs[0];
        assert!(
            !j.state.is_final() || j.state == ProcessingState::Completed,
            "{j:?}"
        );
        j.state.is_final()
    });
    let version = dir.join(format!(
        "voice-fx/{}.voice-fx.wav",
        raw.file_stem().unwrap().to_str().unwrap()
    ));
    for v in [version, dir.join("voice-fx/Mix.voice-fx.wav")] {
        let x = samples(&v);
        assert_eq!(x.len() as u64, total, "{}", v.display());
        for at in [slack, changed + slack, off + slack, frames + slack] {
            assert!(not_the_voice(&x, at, at + RATE / 2).0 > 0.2, "at {at}");
        }
    }
    assert!(before == (fs::read(&raw).unwrap(), fs::read(&mix_file).unwrap()));
}

/// The real engine behind a script that also says "the effect failed" when the file `fault` is
/// there: a fault cannot be made with sound (the chain in front stops NaN).
fn engine_with_faults(temp: &Temp, engine: &Path) -> (PathBuf, PathBuf) {
    let (script, fault) = (temp.0.join("engine.sh"), temp.0.join("fault"));
    let text = format!(
        r#"#!/bin/sh
(
  while [ -e "/proc/$$/exe" ]; do
    if [ -e "{fault}" ]; then
      rm -f "{fault}"
      printf '%s\n' '{{"msg":"voice-fx-fault","device":"{MIC}","channel":0,"reason":"a test","muted":true}}'
    fi
    sleep 0.05
  done
) &
exec "{engine}" "$@"
"#,
        fault = fault.display(),
        engine = engine.display(),
    );
    fs::write(&script, text).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    (script, fault)
}

#[test]
fn a_fault_mutes_the_take_and_the_tripped_fuse_refuses_the_assistant() {
    let Some(engine) = binary("norse-voice-engine") else {
        return;
    };
    let temp = Temp::new();
    let (script, fault) = engine_with_faults(&temp, &engine);
    let Some(svc) = Service::start(&temp, &script) else {
        return;
    };
    let (mut app, mut mcp) = (svc.client("app"), svc.client("mcp"));
    fx(app.call(&set(Some("robot"), None, Some(true))).unwrap());
    let (_, dir) = record(&mut app, &start("Fault"));
    reach(&mut app, RATE);
    fs::write(&fault, "").unwrap();
    until("the fault is shown", || {
        channel(&mut app).fault.is_some_and(|f| f.muted)
    });
    let muted_at = reach(&mut app, 0);
    assert!(!channel(&mut app).on);
    // The assistant may say off, which does not bring the voice back.
    fx(mcp.call(&set(None, None, Some(false))).unwrap());
    assert!(channel(&mut app).fault.is_some());
    reach(&mut app, muted_at + RATE * 3 / 2);
    stop(&mut app);
    let (raw, mix_file) = raw_and_mix(&dir);
    let (r, m) = (samples(&raw), samples(&mix_file));
    let quiet = muted_at + RATE / 2;
    assert!(not_the_voice(&m, quiet, m.len() as u64).1 < 1e-6, "muted");
    assert!(
        not_the_voice(&r, quiet, r.len() as u64).1 > 0.05,
        "raw goes on"
    );
    let uses = read_voice_fx_uses(&dir);
    assert_eq!(uses.len(), 1);
    assert!(uses[0].end_frame.unwrap() <= quiet, "{uses:?}");

    // Two more trip the fuse. The live mix keeps the engine up.
    assert!(mix(&mut app, Some(true)).on);
    for _ in 0..2 {
        fx(app.call(&set(None, None, Some(true))).unwrap());
        until("the engine runs it", || channel(&mut app).running);
        fs::write(&fault, "").unwrap();
        until("the fault is shown", || channel(&mut app).fault.is_some());
    }
    mix(&mut app, Some(false));
    let s = fx(app.call(&Request::VoiceFxStatus { channel: None }).unwrap());
    assert!(!s.available, "{s:?}");
    // Neither the mix nor a recording stands in the way: it is the fuse that refuses.
    for r in [
        set(None, None, Some(true)),
        set(Some("giant"), None, Some(true)),
    ] {
        let why = refused(mcp.call(&r).unwrap());
        assert!(why.contains("Try again"), "{why}");
        assert!(refused(app.call(&r).unwrap()).contains("Try again"));
    }
    refused(mcp.call(&Request::VoiceFxRetry).unwrap());
    // Choosing without switching on, and off, are fine.
    let s = fx(mcp.call(&set(Some("giant"), None, None)).unwrap());
    assert!(!s.channels[0].on && s.channels[0].fault.is_some());
    fx(mcp.call(&set(None, None, Some(false))).unwrap());
    fx(app.call(&Request::VoiceFxRetry).unwrap());
    let s = fx(mcp.call(&set(None, None, Some(true))).unwrap());
    assert!(s.channels[0].on);
    assert!(
        s.channels[0].fault.is_some(),
        "the mute is the person's to lift"
    );
    let s = fx(app.call(&set(None, None, Some(true))).unwrap());
    assert!(s.channels[0].on && s.channels[0].fault.is_none());
}

fn engine_pid(of: u32) -> Option<u32> {
    fs::read_dir("/proc").unwrap().flatten().find_map(|e| {
        let pid = e.file_name().to_str()?.parse::<u32>().ok()?;
        let stat = fs::read_to_string(e.path().join("stat")).ok()?;
        let (head, rest) = stat.rsplit_once(')')?;
        let mut rest = rest.split_whitespace();
        let (state, parent) = (rest.next()?, rest.next()?);
        (head.contains("norse-voice-eng") && state != "Z" && parent == of.to_string())
            .then_some(pid)
    })
}

#[test]
fn the_source_and_the_effect_survive_an_engine_crash_and_only_the_source_a_restart() {
    let Some(engine) = binary("norse-voice-engine") else {
        return;
    };
    let temp = Temp::new();
    let Some(svc) = Service::start(&temp, &engine) else {
        return;
    };
    let mut app = svc.client("app");
    fx(app
        .call(&set(Some("disguise"), Some(80.0), Some(true)))
        .unwrap());
    mix(&mut app, Some(true));
    let up = |app: &mut Client| {
        let m = mix(app, None);
        m.active && m.devices == [MIC]
    };
    until("the source is up", || up(&mut app));
    until("the effect runs", || channel(&mut app).running);
    let old = engine_pid(svc.child.id()).expect("the engine runs");
    let killed = Command::new("kill").args(["-9", &old.to_string()]).status();
    assert!(killed.unwrap().success());
    until("a new engine", || {
        engine_pid(svc.child.id()).is_some_and(|p| p != old)
    });
    until("the source is back", || up(&mut app));
    until("the effect is back", || {
        let c = channel(&mut app);
        c.on && c.running
    });
    drop(app);
    drop(svc);

    let Some(svc) = Service::start(&temp, &engine) else {
        return;
    };
    let mut app = svc.client("app");
    until("the source is restored", || up(&mut app));
    let c = channel(&mut app);
    assert!(!c.on && !c.running, "off after a restart: {c:?}");
    assert_eq!((c.effect.as_deref(), c.amount), (Some("disguise"), 80.0));
    mix(&mut app, Some(false));
    until("the engine stops", || engine_pid(svc.child.id()).is_none());
}

/// Hidden (D17.58), as in the public alpha: with an effect remembered in `config.toml` and the mix
/// on at start, the real engine gives the plain voice, a take has no notes about effects, and the
/// real command line neither lists nor runs the commands.
#[test]
fn switched_off_an_effect_from_before_is_never_heard() {
    let (Some(engine), Some(ctl)) = (binary("norse-voice-engine"), binary("norse-voice-ctl"))
    else {
        return;
    };
    let temp = Temp::new();
    let config = temp.0.join("config/norse-voice/config.toml");
    let text = format!("voice-mix = true\n\n[voice-fx.{MIC}]\neffect = \"robot\"\namount = 90.0\n");
    fs::write(&config, &text).unwrap();
    let Some(svc) = Service::start(&temp, &engine) else {
        return;
    };
    let mut app = svc.client("app");
    assert!(app.experimental().is_none());
    until("the source is on", || mix(&mut app, None).active);
    for r in [
        set(Some("robot"), Some(50.0), Some(true)),
        set(None, None, Some(true)),
        Request::VoiceFxStatus { channel: None },
    ] {
        assert_eq!(refused(app.call(&r).unwrap()), nv_ipc::VOICE_FX_OFF);
    }
    let run = |args: &[&str]| {
        let mut c = Command::new(&ctl);
        c.arg("--socket").arg(&svc.socket).args(args);
        temp.apply_env(&mut c);
        c.output().unwrap()
    };
    let help = String::from_utf8(run(&["--help"]).stdout).unwrap();
    assert!(help.contains("voice-mix") && !help.contains("voice-fx"));
    assert!(!run(&["voice-fx", "on"]).status.success());

    let (_, dir) = record(&mut app, &start("Plain"));
    reach(&mut app, RATE * 3 / 2);
    stop(&mut app);
    assert!(read_voice_fx_uses(&dir).is_empty());
    let (raw, mix_file) = raw_and_mix(&dir);
    for f in [raw, mix_file] {
        let x = samples(&f);
        let (odd, level) = not_the_voice(&x, RATE / 4, x.len() as u64);
        assert!(odd < 0.01 && level > 0.04, "{}: {odd} {level}", f.display());
    }
    assert_eq!(fs::read_to_string(&config).unwrap(), text, "left as it was");
}
