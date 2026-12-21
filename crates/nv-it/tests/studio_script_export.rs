//! A take read from a script with headings: back a line while recording, then one file per heading
//! and one per line from the real service.

mod common;

use common::{Temp, binary};
use nv_ipc::{Client, ExportJobState, ExportWhat, Request, Response, StudioCaller};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BY: StudioCaller = StudioCaller::User;

struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn back_a_line_while_recording_then_a_file_per_heading_and_per_line() {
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
        .args(["--audio-fake", "signal=sine,hz=310,level=-20,channels=2"])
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
    let mut c = Client::connect_to(&temp.socket(), "script-export").unwrap();
    let mut ask = |r: Request| c.call(&r).unwrap();

    let script = "# Opening\n\nHello and welcome.\n\n# Closing\n\nThat was it.\n\nGoodbye now.\n";
    let r = ask(Request::StudioLoadScript {
        text: Some(script.into()),
        path: None,
        one_line_per_row: false,
        by: BY,
    });
    assert!(!matches!(r, Response::Error { .. }), "{r:?}");
    let Response::StudioTransport { status } = ask(Request::StudioStart {
        name: Some("Read".into()),
        sources: vec!["sim-wireless-micro".into()],
        count_in_secs: None,
        by: BY,
        confirm_token: None,
    }) else {
        panic!("no recording");
    };
    let take = status.take_id.unwrap();
    let read = || std::thread::sleep(Duration::from_millis(700));
    // Line 1, line 2, line 3, back to line 2 while it records, and on.
    read();
    for (next, line) in [(true, 1), (true, 2), (false, 1), (true, 2)] {
        let r = ask(if next {
            Request::StudioNextLine { by: BY }
        } else {
            Request::StudioPrevLine { by: BY }
        });
        let Response::StudioPrompter { state } = r else {
            panic!("{r:?}");
        };
        assert_eq!(state.line_index, line);
        read();
    }
    let r = ask(Request::StudioStop { by: BY });
    assert!(!matches!(r, Response::Error { .. }), "{r:?}");

    let Response::StudioTake { take: detail } = ask(Request::StudioGetTake { take: take.clone() })
    else {
        panic!("no take");
    };
    let tries: Vec<usize> = detail.line_takes.iter().map(|g| g.takes.len()).collect();
    assert_eq!(tries, [1, 2, 2], "line 2 and 3 were read twice");
    assert!(detail.line_takes[1].takes[1].chosen, "the last one is used");
    // What was read again is cut, as one step the person can undo.
    assert_eq!(nv_ipc::UnusedTakes::of(&detail).takes, 0);
    let retakes = detail.edits.cuts.iter().filter(|c| c.why == "retake");
    let cut: u64 = retakes.map(|c| c.to - c.from).sum();
    let first_tries = [
        &detail.line_takes[1].takes[0],
        &detail.line_takes[2].takes[0],
    ];
    let tried: u64 = first_tries.iter().map(|t| t.to_frame - t.from_frame).sum();
    assert_eq!(cut, tried);
    assert_eq!(detail.edits.edited_frames, detail.summary.frames - cut);
    let heads: Vec<&str> = detail
        .script_parts
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(heads, ["Opening", "Closing"]);
    assert!(detail.edits.parts.is_empty());

    let mut export = |what: ExportWhat| -> Vec<(String, u64)> {
        let r = ask(Request::StudioExportStart {
            take: take.clone(),
            preset: Some("youtube-voice-wav".into()),
            format: None,
            what,
            target_dir: None,
            edited: true,
            by: BY,
            base_name: None,
            conflict: None,
            tracks: None,
            range: None,
            split_at_pauses: false,
            loudness_override: None,
            chapter_timestamps: false,
            enhanced: false,
        });
        let Response::StudioExportJob { job } = r else {
            panic!("{r:?}");
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let r = ask(Request::StudioExportStatus {
                job_id: job.job_id.clone(),
            });
            let Response::StudioExportJob { job } = r else {
                panic!("{r:?}");
            };
            if job.state == ExportJobState::Done {
                let name =
                    |p: &std::path::Path| p.file_name().unwrap().to_str().unwrap().to_owned();
                return job
                    .files
                    .iter()
                    .map(|f| (name(&f.path), f.frames))
                    .collect();
            }
            let on = matches!(job.state, ExportJobState::Queued | ExportJobState::Running);
            assert!(on && Instant::now() < deadline, "{job:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let names =
        |files: &[(String, u64)]| -> Vec<String> { files.iter().map(|f| f.0.clone()).collect() };
    let parts = export(ExportWhat::Parts);
    assert_eq!(
        names(&parts),
        ["Read - 01 Opening.wav", "Read - 02 Closing.wav"]
    );
    let lines = export(ExportWhat::Lines);
    assert_eq!(
        names(&lines),
        [
            "Read - 01 Hello and welcome.wav",
            "Read - 02 That was it.wav",
            "Read - 03 Goodbye now.wav"
        ]
    );
    let line2 = &detail.line_takes[1].takes[1];
    assert_eq!(lines[1].1, line2.to_frame - line2.from_frame);
    let whole = export(ExportWhat::Mix);
    assert_eq!(whole[0].1, detail.edits.edited_frames);

    // The take was not edited since it stopped, so it can be continued.
    let r = ask(Request::StudioContinueTake {
        take: take.clone(),
        allow_edited: false,
        by: BY,
        confirm_token: None,
    });
    assert!(!matches!(r, Response::Error { .. }), "{r:?}");
    let r = ask(Request::StudioStop { by: BY });
    assert!(!matches!(r, Response::Error { .. }), "{r:?}");
    let r = ask(Request::StudioEditUndo {
        take,
        by: None,
        expect_version: None,
    });
    assert!(!matches!(r, Response::Error { .. }), "{r:?}");
}
