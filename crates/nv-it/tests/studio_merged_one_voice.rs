//! A wireless receiver in Merged mode sends one voice on both channels. The mix holds it once, and
//! a switch to Split (two voices) while recording is heard from there on: then each transmitter has
//! its own strip, with its own chain and fader.

mod common;

use common::{Temp, binary};
use nv_core::Value;
use nv_ipc::{Client, Request, Response, StudioCaller};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SOURCE: &str = "sim-wireless-micro";

struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The level of the first channel over `[from, to)`.
fn rms(path: &Path, from: u64, to: u64) -> f64 {
    let mut r = hound::WavReader::open(path).unwrap();
    let spec = r.spec();
    let (skip, step) = (from as usize, usize::from(spec.channels));
    let x: Vec<f64> = match spec.sample_format {
        hound::SampleFormat::Float => r.samples::<f32>().map(|s| f64::from(s.unwrap())).collect(),
        hound::SampleFormat::Int => {
            let full = f64::from(1u32 << (spec.bits_per_sample - 1));
            let all = r.samples::<i32>();
            all.map(|s| f64::from(s.unwrap()) / full).collect()
        }
    };
    let n = (to - from) as usize;
    let part = x.iter().step_by(step).skip(skip).take(n);
    (part.map(|s| s * s).sum::<f64>() / n as f64).sqrt()
}

fn levels(channel: &str, fader_db: Option<f32>, mute: Option<bool>) -> Request {
    Request::StudioMixerSetControl {
        channel: channel.into(),
        fader_db,
        pan: None,
        mute,
        solo: None,
        by: StudioCaller::User,
    }
}

#[test]
fn the_mix_follows_merged_split_the_strips_and_the_faders() {
    let (Some(daemon), Some(engine)) = (binary("norse-voiced"), binary("norse-voice-engine"))
    else {
        return;
    };
    let temp = Temp::new();
    let mut c = Command::new(daemon);
    temp.apply_env(&mut c);
    let child = c
        .args(["--sim", "wireless-micro", "--no-hardware", "--socket"])
        .arg(temp.socket())
        .arg("--usb-root")
        .arg(temp.0.join("usb"))
        .arg("--engine")
        .arg(engine)
        .args([
            "--audio-fake",
            "signal=sine,hz=310,level=-20,channels=2,layout=merged",
        ])
        .env("XDG_DATA_HOME", temp.0.join("data"))
        .env("XDG_MUSIC_DIR", temp.0.join("music"))
        .env("NV_LOGIND_BUS", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start norse-voiced");
    let _service = Service(child);
    let deadline = Instant::now() + Duration::from_secs(20);
    while Client::connect_to(&temp.socket(), "probe").is_err() {
        assert!(Instant::now() < deadline, "norse-voiced did not answer");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut c = Client::connect_to(&temp.socket(), "one-voice").unwrap();
    let mut ask = |r: Request| c.call(&r).unwrap();

    let Response::StudioTransport { status } = ask(Request::StudioStart {
        name: Some("Merged".into()),
        sources: vec![SOURCE.into()],
        count_in_secs: None,
        by: StudioCaller::User,
        confirm_token: None,
    }) else {
        panic!("no recording");
    };
    let (take, dir) = (status.take_id.unwrap(), status.take_dir.unwrap());
    assert!(dir.starts_with(&temp.0), "{}", dir.display());

    let reach = |ask: &mut dyn FnMut(Request) -> Response, frames: u64| -> u64 {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let Response::StudioStatus { status } = ask(Request::StudioStatus) else {
                panic!("no status");
            };
            if status.position_frames >= frames {
                return status.position_frames;
            }
            assert!(Instant::now() < deadline, "{status:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let one_voice = |ask: &mut dyn FnMut(Request) -> Response| -> bool {
        let Response::StudioMixerState { state } = ask(Request::StudioMixerGet) else {
            panic!("no mixer");
        };
        state.channels.iter().any(|c| c.one_voice)
    };

    assert!(one_voice(&mut ask), "a receiver starts in Merged");
    let switched = reach(&mut ask, 96_000);
    let r = ask(Request::Set {
        device: SOURCE.into(),
        param: "routing".into(),
        value: Value::Choice(1),
    });
    assert!(matches!(r, Response::Set { .. }), "{r:?}");
    assert!(!one_voice(&mut ask));
    let split = reach(&mut ask, switched + 120_000);

    // Each transmitter has a strip of its own: TX2 6 dB up by its chain, and TX1 muted.
    let (tx1, tx2) = (format!("{SOURCE}/tx1"), format!("{SOURCE}/tx2"));
    let r = ask(Request::StudioMixerSet {
        channel: tx2.clone(),
        param: "trim.gain".into(),
        value: 6.0,
        by: StudioCaller::User,
    });
    assert!(!matches!(r, Response::Error { .. }), "{r:?}");
    ask(levels(&tx1, None, Some(true)));
    let shaped = reach(&mut ask, split + 120_000);
    // The faders: TX1 back, TX2 out, and the whole mix 6 dB down.
    ask(levels(&tx1, None, Some(false)));
    ask(levels(&tx2, None, Some(true)));
    ask(levels("mix", Some(-6.0), None));
    let end = reach(&mut ask, shaped + 120_000);
    ask(Request::StudioStop {
        by: StudioCaller::User,
    });

    let Response::StudioTake { take: t } = ask(Request::StudioGetTake { take }) else {
        panic!("no take");
    };
    let level = |name: &str, from: u64, to: u64| -> f64 {
        let track = t.summary.tracks.iter().find(|t| t.name == name).unwrap();
        rms(&dir.join(&track.file), from, to)
    };
    // In the middle of the stereo picture each side gets -3 dB of the voice.
    let side = std::f64::consts::FRAC_1_SQRT_2;
    for (from, to, voices) in [
        (24_000, 72_000, 1.0),
        (split - 48_000, split, 2.0),
        (shaped - 48_000, shaped, 1.995),
        (end - 48_000, end, 0.501),
    ] {
        let voice = level("TX1", from, to);
        assert!((level("TX2", from, to) / voice - 1.0).abs() < 0.01);
        let heard = level("Mix", from, to) / (voice * side);
        assert!(
            (heard - voices).abs() < 0.02,
            "the voice is in the mix {heard:.3} times, not {voices}"
        );
    }
}
